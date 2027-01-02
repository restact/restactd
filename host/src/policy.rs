//! Authorization: the canonical-matcher policy profile (ADR-0017, ADR-0007).
//!
//! A per-verb policy `{ owner, read, execute, write }` where each action is an
//! OR-list of canonical subject matchers (`public`/`owner`/`sub:`/`role:`/
//! `group:`/`scope:`/`claim:`) — the same vocabulary the per-property ACLs
//! (ADR-0020) and object `$policy` (ADR-0031) use. Evaluation is default-deny:
//! access is granted only if some matcher in the action's list admits the
//! principal (an empty list admits no one). Verb policy began as the MOO
//! `public`/`owner` subset; those two tokens remain the default and the simple
//! case, now generalized to the full matcher set (ADR-0026 pairs OIDC's real
//! roles/groups/scopes with these matchers).

use crate::auth::Principal;
use crate::registry::CodeWriter;

/// An action governed by policy. `Execute` is enforced on invoke; `Read`/`Write`
/// gate the verb-property management plane (read-code/write-code, Milestone F-1);
/// `Manage` gates policy replacement and verb deletion (ADR-0060 D3).
#[derive(Clone, Copy, Debug)]
pub enum Action {
    Read,
    Execute,
    Write,
    /// Owner-authority actions: `PUT :verb/policy` and `DELETE :verb/code`
    /// (ADR-0060 D3). Evaluated as the implicit matcher list `[Subject::Owner]` —
    /// there is no stored `manage` field to parse (the canonical policy profile
    /// has no `manage` dimension; a future canonical-policy `manage` rule list is
    /// out of scope here).
    Manage,
}

/// Server-wide policy for how deploying a verb relates to the existence of the
/// object it binds to (ADR-0030). Selected by `RESTACT_OBJECT_BINDING`; advertised
/// in discovery as `service.objectBinding`. This is a *coupled vs decoupled* axis:
///
/// - `Implicit` (default): verbs and object data are independent planes — deploy
///   neither requires nor creates the object (today's behavior, the FaaS-style
///   model the protocol has always allowed).
/// - `Strict`: the object is the primary entity that owns its verbs; deploying a
///   verb on a missing object is *refused*, and deleting the object cascades to the
///   verbs bound to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectBinding {
    Implicit,
    Strict,
}

impl ObjectBinding {
    /// Parse the `RESTACT_OBJECT_BINDING` value on a host with NO authentication
    /// (test-only now: boot uses [`resolve_object_binding`], which also knows the
    /// authenticated-host default, ADR-0113).
    #[cfg(test)]
    pub fn from_env_str(s: Option<&str>) -> Self {
        match s.map(str::trim) {
            Some("strict") => ObjectBinding::Strict,
            _ => ObjectBinding::Implicit,
        }
    }
    /// Parse the mode a parent resolved and handed a worker: only `implicit` and `strict`, never
    /// re-resolved by authentication posture, so an absent or unknown value is refused.
    pub fn for_worker(s: Option<&str>) -> Result<Self, String> {
        match s {
            Some("implicit") => Ok(ObjectBinding::Implicit),
            Some("strict") => Ok(ObjectBinding::Strict),
            Some(_) => Err("worker refused to start: RESTACT_OBJECT_BINDING is not `implicit` or `strict` (the parent hands the resolved mode to every isolation worker)".to_string()),
            None => Err("worker refused to start: RESTACT_OBJECT_BINDING is not set (the parent hands the resolved mode to every isolation worker)".to_string()),
        }
    }
    /// The discovery / wire token.
    pub fn as_str(self) -> &'static str {
        match self {
            ObjectBinding::Implicit => "implicit",
            ObjectBinding::Strict => "strict",
        }
    }
    /// The coupled mode treats the object as the entity that owns its verbs: the
    /// deploy-time gate applies and object DELETE cascades to bound verbs.
    pub fn is_coupled(self) -> bool {
        matches!(self, ObjectBinding::Strict)
    }
}

/// Who may define, change or remove a verb on an existing object under a coupled binding (ADR-0030): its owner,
/// while the owner may write it. `may_write` is asked of the owner only.
pub(crate) fn owner_may_bind<E>(
    owner: &str,
    principal: &Principal,
    may_write: impl FnOnce() -> Result<bool, E>,
) -> Result<bool, E> {
    Ok(owner == principal.label() && may_write()?)
}

/// Why [`resolve_object_binding`] chose the mode it did (restact#282, ADR-0113). The
/// boot lines and tests key on this, never on re-parsing the raw string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindingReason {
    /// Unset/empty on a host with no authentication configured: today's `implicit`.
    UnsetAnonymous,
    /// Unset/empty on a host with authentication configured: `strict` (ADR-0113).
    UnsetAuthenticated,
    /// A recognized value, honored as given.
    Explicit,
    /// An unrecognized value on a host with no authentication: `implicit`, warned.
    UnrecognizedAnonymous,
    /// An unrecognized value on an authenticated host: falls back CLOSED to `strict`.
    UnrecognizedAuthenticated,
}

/// "Is authentication configured?" — the draft's own phrase (§Authorization): ANY of
/// an HS256 secret, an OIDC verifier, or a trusted forwarded-identity header. The ONE
/// definition: `AppState::auth_configured`, the `RESTACT_ADMIN_REOWN` parse and the
/// object-binding resolver all call this, so they can never disagree. Callable at
/// boot, before any `AppState` exists.
pub fn auth_configured(jwt_secret: bool, oidc: bool, trusted_header: bool) -> bool {
    jwt_secret || oidc || trusted_header
}

/// Resolve `RESTACT_OBJECT_BINDING` (read once at boot, server process only) against
/// whether authentication is configured (restact#282):
/// unset/empty -> `strict` when authenticated, else `implicit`; an explicit
/// `implicit` is honored (the caller warns when authenticated); `strict` as given
/// ([`removed_binding_value`] refuses the removed `auto-create` first); an unrecognized value
/// -> `strict` when authenticated (a typo is not an explicit choice), else `implicit`.
pub fn resolve_object_binding(raw: Option<&str>, auth_configured: bool) -> (ObjectBinding, BindingReason) {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None if auth_configured => (ObjectBinding::Strict, BindingReason::UnsetAuthenticated),
        None => (ObjectBinding::Implicit, BindingReason::UnsetAnonymous),
        Some("implicit") => (ObjectBinding::Implicit, BindingReason::Explicit),
        Some("strict") => (ObjectBinding::Strict, BindingReason::Explicit),
        Some(_) if auth_configured => (ObjectBinding::Strict, BindingReason::UnrecognizedAuthenticated),
        Some(_) => (ObjectBinding::Implicit, BindingReason::UnrecognizedAnonymous),
    }
}

/// The refusal for `RESTACT_OBJECT_BINDING=auto-create`, a removed mode: mapping it to a fallback
/// would silently uncouple a host whose operator asked for coupling (ADR-0189).
pub fn removed_binding_value(raw: Option<&str>) -> Option<&'static str> {
    match raw.map(str::trim) {
        Some("auto-create") => Some(
            "RESTACT_OBJECT_BINDING=auto-create was removed; use strict (create the object, then deploy) or implicit",
        ),
        _ => None,
    }
}

/// A verb's authorization policy: each action is an OR-list of canonical subject
/// matchers (`Subject`). `public`/`owner` are the common case and the
/// default; any matcher in the vocabulary may appear (ADR-0007).
#[derive(Clone, Debug)]
pub struct Policy {
    /// The owning subject; `"anonymous"` for a verb uploaded without auth.
    pub owner: String,
    /// Subjects allowed to read the verb's code, policy, metadata and declared properties.
    /// Discovery lists the verb to these subjects, to `execute`'s, and to the owner (ADR-0139 D1).
    pub read: Vec<Subject>,
    /// Subjects allowed to execute the verb.
    pub execute: Vec<Subject>,
    /// Subjects allowed to change the verb's code (a redeploy included) and declared properties,
    /// roll it back, and read its deployment history. Replacing its policy and removing it are
    /// owner-only (ADR-0060 D3).
    pub write: Vec<Subject>,
}

impl Policy {
    /// Default profile: owner-writable, publicly readable and executable.
    pub fn default_for(owner: &str) -> Self {
        Self {
            owner: owner.to_string(),
            read: vec![Subject::Public],
            execute: vec![Subject::Public],
            write: vec![Subject::Owner],
        }
    }

    /// ADR-0108 D1: the profile a verb is born with through `POST /act/modules`:
    /// every stored action owner-only. `default_for` keeps its public profile.
    pub fn owner_only(owner: &str) -> Self {
        Self {
            owner: owner.to_string(),
            read: vec![Subject::Owner],
            execute: vec![Subject::Owner],
            write: vec![Subject::Owner],
        }
    }

    fn list(&self, action: Action) -> &[Subject] {
        match action {
            Action::Read => &self.read,
            Action::Execute => &self.execute,
            Action::Write => &self.write,
            // `Manage` has no stored matcher list — `allows` special-cases it
            // below before ever reaching here; this arm is unreachable.
            Action::Manage => &[],
        }
    }

    /// Default-deny: granted only if some matcher in the action's list admits
    /// `p`. An empty list admits no one. The `owner` matcher resolves against
    /// this policy's `owner`. `Manage` (ADR-0060 D3) is the implicit owner-only
    /// matcher — never stored, never parsed from a policy body.
    ///
    /// `readers` resolves the verb-only `readers:<path>` matcher (ADR-0108 D7)
    /// against the live object store; a request-scoped resolver may answer a repeat from the same request.
    pub(crate) fn allows(&self, action: Action, p: &Principal, readers: &dyn ReadersResolver) -> Decision {
        if matches!(action, Action::Manage) {
            return Subject::Owner.matches(p, &self.owner).into();
        }
        // An admit wins wherever it stands, so a matcher that could not tell does not end the walk.
        let mut answer = Decision::Refuses;
        for s in self.list(action) {
            match s.matches_verb(p, &self.owner, readers) {
                Decision::Admits => return Decision::Admits,
                Decision::Unknown => answer = Decision::Unknown,
                Decision::Refuses => {}
            }
        }
        answer
    }

    /// ADR-0139 D1: whether discovery lists this verb to `p` -- the policy admits `p` for read or
    /// execute, or `p` owns it. A path-scoped sub-token reaches no verb route, so it sees none.
    pub(crate) fn visible_to(&self, p: &Principal, readers: &dyn ReadersResolver) -> bool {
        self.visibility(p, readers).admits()
    }

    /// [`Policy::visible_to`], telling an undecided policy from a refusal.
    pub(crate) fn visibility(&self, p: &Principal, readers: &dyn ReadersResolver) -> Decision {
        if p.sub_scope.is_some() {
            return Decision::Refuses;
        }
        let mut answer = Decision::Refuses;
        for action in [Action::Read, Action::Execute, Action::Manage] {
            match self.allows(action, p, readers) {
                Decision::Admits => return Decision::Admits,
                Decision::Unknown => answer = Decision::Unknown,
                Decision::Refuses => {}
            }
        }
        answer
    }
}

// ---- canonical subject matchers (ADR-0007) ----------------------------------
//
// One matcher vocabulary, evaluated against the authenticated `Principal`, shared
// by the verb `Policy` above (ADR-0032 generalized it from the MOO public/owner
// subset to these matchers, as OR-lists), per-property ACLs (ADR-0020), and
// object `$policy` (ADR-0031). `public`/`owner` remain the verb-policy default.

/// One canonical authorization subject matcher.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Subject {
    /// Anyone (including anonymous).
    Public,
    /// The resource owner: the verb's `owner` in a [`Policy`]; in a [`PropAcl`] or an object
    /// `$policy`, the object's `$owner` (the writer, on a creating write), except that a
    /// `shared` property's ACL takes the declaring verb's owner (ADR-0112 D5).
    Owner,
    /// A specific token subject (`sub:` claim).
    Sub(String),
    /// A role the token carries (`roles` claim, or the one the operator names for OIDC).
    Role(String),
    /// A group the token carries (`groups` claim, or the one the operator names for OIDC / trusted groups header).
    Group(String),
    /// An OAuth scope the token carries (`scope` claim).
    Scope(String),
    /// An arbitrary token claim equals a value (`claim:<k>=<v>`).
    Claim(String, String),
    /// The subject named by THIS instance's property value (`prop:<name>`,
    /// ADR-0042): admits a principal whose subject equals the concrete object's
    /// stored value for `<name>`. Per-instance, so it is meaningful only where
    /// an instance attribute map exists (per-property ACLs and object `$policy`)
    /// — without one it admits no one (fail closed), and the verb-policy
    /// management path rejects it outright.
    Prop(String),
    /// `readers:<path>` (ADR-0108 D7): admits whoever may `read` the concrete
    /// object at `<path>`. VERB POLICY ONLY; the parsers produce it only through
    /// [`Subject::parse_verb`] / [`Subject::try_parse_verb`] — the shared lenient
    /// [`Subject::parse`] still returns `Never` for it, so object `$policy` and
    /// property ACLs (which load through `parse_subjects`) stay deny-all.
    /// Evaluated live, only via `Subject::matches_verb` at the verb-policy
    /// enforcement sites; every other evaluation path treats it as a non-match.
    Readers(String),
    /// A malformed/unknown matcher — admits no one (fail closed). Holds the word it was parsed from.
    Never(String),
    /// The readers an object would have from above without a `$policy` (ADR-0062). Only the `read` list of an object's
    /// own `$policy` holds it (`parse_read_list`); it matches nobody itself, and the resolver adds those readers.
    Inherited,
    /// The recorded owner of the object written or deleted. Only `write` and `delete` of a `$policy` with
    /// `inherit: true` hold it (`parse_change_list`); it matches nobody itself, as it needs that object's row.
    Creator,
}

/// What a matcher or a verb-policy check answered (ADR-0108 D7). Only `Admits` grants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Decision {
    Admits,
    Refuses,
    /// Nothing admitted and a store read the answer depends on failed. A site that answers the caller says
    /// `503`; any other treats it as a refusal.
    Unknown,
}

impl Decision {
    /// The yes or no of a site for which `Unknown` is a refusal.
    pub(crate) fn admits(self) -> bool {
        self == Decision::Admits
    }
}

impl From<bool> for Decision {
    fn from(admits: bool) -> Self {
        if admits {
            Decision::Admits
        } else {
            Decision::Refuses
        }
    }
}

/// Answers "can THIS principal read the object at `path` right now?" for the
/// verb-only `readers:<path>` matcher (ADR-0108 D7). Implementations must read
/// the live store per request, or per call where no request is live, and fail closed: an absent object
/// or a read the principal does not hold answers `Refuses`, a store error `Unknown`.
/// The principal is passed exactly as being checked (sub-token confinement and
/// registrant attenuation included), never widened.
pub trait ReadersResolver {
    fn principal_can_read(&self, path: &str, principal: &Principal) -> Decision;
}

/// A resolver with no store behind it: every `readers:` matcher is a non-match.
/// For unit tests of list matching.
#[cfg(test)]
pub struct NoReadersResolver;

#[cfg(test)]
impl ReadersResolver for NoReadersResolver {
    fn principal_can_read(&self, _path: &str, _principal: &Principal) -> Decision {
        Decision::Refuses
    }
}

impl Subject {
    /// Parse one matcher token: `public | owner | sub:<id> | role:<r> |
    /// group:<g> | scope:<s> | claim:<k>=<v> | prop:<name>`. Anything else
    /// fails closed (`Never`).
    pub fn parse(s: &str) -> Subject {
        let word = s;
        let s = s.trim();
        match s {
            "public" => Subject::Public,
            "owner" => Subject::Owner,
            _ => {
                if let Some(v) = s.strip_prefix("sub:") {
                    Subject::Sub(v.to_string())
                } else if let Some(v) = s.strip_prefix("role:") {
                    Subject::Role(v.to_string())
                } else if let Some(v) = s.strip_prefix("group:") {
                    Subject::Group(v.to_string())
                } else if let Some(v) = s.strip_prefix("scope:") {
                    Subject::Scope(v.to_string())
                } else if let Some(v) = s.strip_prefix("claim:") {
                    match v.split_once('=') {
                        Some((k, val)) => Subject::Claim(k.to_string(), val.to_string()),
                        None => Subject::Never(word.to_string()),
                    }
                } else if let Some(v) = s.strip_prefix("prop:") {
                    // The name must be a plain declared-property name (so the
                    // `$`/`@` reserved namespaces are unrepresentable, ADR-0042).
                    if is_valid_prop_matcher_name(v) {
                        Subject::Prop(v.to_string())
                    } else {
                        Subject::Never(word.to_string())
                    }
                } else {
                    Subject::Never(word.to_string())
                }
            }
        }
    }

    /// Verb-policy parse (ADR-0108 D7): [`Subject::parse`] plus the verb-only
    /// `readers:<path>` matcher. The prefix is case-sensitive and exact (no
    /// surrounding whitespace); the path, read without one leading `/`, must be a
    /// concrete object path (`crate::egress::valid_object_path`) with no wildcard
    /// (`*`) or `{…}` segment. Anything malformed fails closed (`Never`).
    pub fn parse_verb(s: &str) -> Subject {
        match s.strip_prefix("readers:") {
            Some(path) => {
                let path = crate::wasm_exec::without_leading_slash(path);
                if crate::egress::valid_object_path(path) && !path.contains(['*', '{', '}']) {
                    Subject::Readers(path.to_string())
                } else {
                    Subject::Never(s.to_string())
                }
            }
            None => Subject::parse(s),
        }
    }

    /// Strict verb-policy parse for the management path (`None` = 400).
    pub fn try_parse_verb(s: &str) -> Option<Subject> {
        match Subject::parse_verb(s) {
            Subject::Never(_) => None,
            other => Some(other),
        }
    }

    /// Strict parse for the untrusted management path: a token that would fail
    /// closed to `Never` (unknown prefix, `claim:` without `=`, a bare unknown
    /// word) is rejected as `None` so the caller can return a 400 rather than
    /// silently storing a deny-all matcher.
    pub fn try_parse(s: &str) -> Option<Subject> {
        match Subject::parse(s) {
            Subject::Never(_) => None,
            other => Some(other),
        }
    }

    /// Whether a written property list or object `$policy` list may hold `word`: a known matcher with its name.
    /// `readers:` is verb policy only.
    pub(crate) fn accepted_in_list(word: &str) -> bool {
        Subject::try_parse(word).is_some_and(|s| !s.has_blank_name())
    }

    /// Whether this is a `sub:`, `role:`, `group:`, `scope:` or `claim:` matcher with a blank name.
    pub(crate) fn has_blank_name(&self) -> bool {
        match self {
            Subject::Sub(name)
            | Subject::Role(name)
            | Subject::Group(name)
            | Subject::Scope(name)
            | Subject::Claim(name, _) => name.trim().is_empty(),
            _ => false,
        }
    }

    /// Render back to the wire token form.
    pub fn as_token(&self) -> String {
        match self {
            Subject::Public => "public".to_string(),
            Subject::Owner => "owner".to_string(),
            Subject::Sub(s) => format!("sub:{s}"),
            Subject::Role(r) => format!("role:{r}"),
            Subject::Group(g) => format!("group:{g}"),
            Subject::Scope(s) => format!("scope:{s}"),
            Subject::Claim(k, v) => format!("claim:{k}={v}"),
            Subject::Prop(n) => format!("prop:{n}"),
            Subject::Readers(path) => format!("readers:{path}"),
            Subject::Never(_) => "never".to_string(),
            Subject::Inherited => "inherited".to_string(),
            Subject::Creator => "creator".to_string(),
        }
    }

    /// Verb-policy matching (ADR-0108 D7): [`Subject::matches`] plus the live
    /// `readers:<path>` matcher, which admits `p` exactly when `readers` says
    /// `p` can read that object right now. The ONLY evaluation path for
    /// `Subject::Readers`; object `$policy` and property ACLs never reach it.
    pub(crate) fn matches_verb(&self, p: &Principal, owner: &str, readers: &dyn ReadersResolver) -> Decision {
        match self {
            Subject::Readers(path) => readers.principal_can_read(path, p),
            other => other.matches(p, owner).into(),
        }
    }

    /// Does this matcher admit `p`? `owner` is the resource owner's subject.
    /// Context-free form: a per-instance `prop:` matcher admits no one here
    /// (fail closed) — use [`Subject::matches_ctx`] where an instance attribute
    /// map is in hand.
    pub fn matches(&self, p: &Principal, owner: &str) -> bool {
        self.matches_ctx(p, owner, None)
    }

    /// Does this matcher admit `p`, given the concrete object's instance
    /// attribute map (ADR-0042)? `prop:<name>` admits a principal whose subject
    /// the instance's stored value for `<name>` names (`named_subjects`, exact
    /// match). Missing attribute, anonymous principal, or no instance context
    /// (`attrs: None`) → no match (fail closed).
    pub fn matches_ctx(&self, p: &Principal, owner: &str, attrs: Option<&crate::store::Attrs>) -> bool {
        match self {
            Subject::Public => true,
            Subject::Owner => match &p.subject {
                Some(s) => s == owner,
                None => owner == "anonymous",
            },
            Subject::Sub(id) => p.subject.as_deref() == Some(id.as_str()),
            Subject::Role(r) => p.roles.iter().any(|x| x == r),
            Subject::Group(g) => p.groups.iter().any(|x| x == g),
            Subject::Scope(s) => p.scopes.iter().any(|x| x == s),
            Subject::Claim(k, v) => p.claims.get(k).map(|x| x == v).unwrap_or(false),
            Subject::Prop(n) => match (&p.subject, attrs.and_then(|a| a.get(n))) {
                (Some(s), Some(v)) => names_subject(v, s),
                _ => false,
            },
            // `readers:` is evaluated only by `matches_verb` (verb policy,
            // ADR-0108 D7); object `$policy`/ACL evaluation never resolves it.
            Subject::Readers(_) | Subject::Never(_) | Subject::Inherited | Subject::Creator => false,
        }
    }
}

/// The subjects the value of a `prop:` property names (ADR-0042): a string names one, a list names each of
/// its strings, anything else nobody. No matcher is read out of a value, and `anonymous` names nobody.
/// A store answers the same question for a value it leaves out of a load: `NamesSubject` in `store.rs`,
/// `Scan::names` in `store/record_scan.rs` and `LOAD_ONLY_SQL` in `pg/store.rs` follow any change here.
fn named_subjects(value: &serde_json::Value) -> impl Iterator<Item = &str> {
    let items = value.as_array().map_or(std::slice::from_ref(value), Vec::as_slice);
    items.iter().filter_map(serde_json::Value::as_str).filter(|s| *s != "anonymous")
}

fn names_subject(value: &serde_json::Value, subject: &str) -> bool {
    #[cfg(test)]
    if value.is_array() {
        LIST_READS.with(|c| c.set(c.get() + 1));
    }
    named_subjects(value).any(|x| x == subject)
}

#[cfg(test)]
thread_local! {
    /// Lists compared with a subject on this thread.
    pub(crate) static LIST_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The `members` that name `p`, each as that one name. A `prop:` matcher answers from it as from the record, so
/// one long list is read once however many rules name it.
pub(crate) fn naming<'a>(
    p: &Principal,
    members: impl Iterator<Item = (&'a String, &'a serde_json::Value)>,
) -> crate::store::Attrs {
    let Some(subject) = p.subject.as_deref() else { return Default::default() };
    members
        .filter(|(_, value)| names_subject(value, subject))
        .map(|(name, _)| (name.clone(), serde_json::Value::from(subject)))
        .collect()
}

/// A `prop:` matcher argument must be a plain property name (the dataProperty
/// grammar): a letter, then letters/digits/`_`/`-`. Keeps the reserved `$`/`@`
/// system namespaces unrepresentable (ADR-0042).
fn is_valid_prop_matcher_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Parse a persisted token list into matchers (lenient: an unknown/malformed
/// token becomes [`Subject::Never`], which denies — fail-closed, never open). The
/// single wire encoding of the matcher vocabulary, shared by verb policy
/// ([`Policy`]), per-property ACLs ([`PropAcl`]), and object [`ObjectPolicy`].
/// Callers that treat an *empty* persisted list as "use the default" must apply
/// that rule themselves — this preserves an explicit empty list verbatim. A repeated matcher is kept once, so
/// a member list it names is compared once.
pub fn parse_subjects(tokens: &[String]) -> Vec<Subject> {
    distinct(tokens.iter().map(|s| Subject::parse(s)))
}

fn distinct(parsed: impl Iterator<Item = Subject>) -> Vec<Subject> {
    let mut subjects: Vec<Subject> = Vec::new();
    for s in parsed {
        if !subjects.contains(&s) {
            subjects.push(s);
        }
    }
    subjects
}

/// [`parse_subjects`] for the `read` list of an object `$policy`, which alone takes `inherited` (ADR-0062).
pub(crate) fn parse_read_list(tokens: &[String]) -> Vec<Subject> {
    distinct(tokens.iter().map(|t| if t.trim() == "inherited" { Subject::Inherited } else { Subject::parse(t) }))
}

/// [`parse_subjects`] for `write` and `delete` of a `$policy` with `inherit: true`, which alone take `creator`.
pub(crate) fn parse_change_list(tokens: &[String]) -> Vec<Subject> {
    distinct(tokens.iter().map(|t| if is_creator_word(t) { Subject::Creator } else { Subject::parse(t) }))
}

/// [`parse_subjects`] for a persisted VERB policy: additionally recognizes the
/// verb-only `readers:<path>` matcher (ADR-0108 D7) so it survives a restart.
pub fn parse_verb_subjects(tokens: &[String]) -> Vec<Subject> {
    tokens.iter().map(|s| Subject::parse_verb(s)).collect()
}

/// The most accounts a verb's `invokerVia` lists, and the most bytes in one entry (ADR-0084 rule 7).
pub(crate) const MAX_INVOKER_VIA: usize = 64;
pub(crate) const MAX_INVOKER_VIA_BYTES: usize = 512;

/// The one answer to every refused `invokerVia`: the member and its limits.
pub(crate) const INVOKER_VIA_ERROR: &str =
    "'invokerVia' takes one \"sub:<id>\" matcher or an array of at most 64, each at most 512 bytes, with a non-empty id";

/// An `invokerVia` list in its stored form. Only `sub:` matchers: any wider matcher would let an account the
/// owner never named ask in another's name.
pub(crate) fn parse_invoker_via(tokens: &[String]) -> Result<Vec<String>, &'static str> {
    if tokens.len() > MAX_INVOKER_VIA {
        return Err(INVOKER_VIA_ERROR);
    }
    tokens
        .iter()
        .map(|t| match Subject::parse(t) {
            Subject::Sub(id) if !id.is_empty() && t.len() <= MAX_INVOKER_VIA_BYTES => Ok(Subject::Sub(id).as_token()),
            _ => Err(INVOKER_VIA_ERROR),
        })
        .collect()
}

/// Whether an `invokerVia` list names the account `subject`.
pub(crate) fn invoker_via_names(list: &[String], subject: &str) -> bool {
    list.iter().any(|e| e.strip_prefix("sub:") == Some(subject))
}

/// Render matchers back to wire tokens, dropping [`Subject::Never`]: a stored word this host does not know
/// matches nobody, and only the verb's own declarations show it ([`render_stored_subjects`]).
pub fn render_subjects(subs: &[Subject]) -> Vec<String> {
    subs.iter().filter(|s| !matches!(s, Subject::Never(_))).map(|s| s.as_token()).collect()
}

/// [`render_subjects`] that gives an unknown matcher's own word, to read a stored declaration back.
pub(crate) fn render_stored_subjects(subs: &[Subject]) -> Vec<String> {
    subs.iter()
        .map(|s| match s {
            Subject::Never(word) => word.clone(),
            known => known.as_token(),
        })
        .collect()
}

/// Parse a `RESTACT_ADMIN_*` env value into admin-endpoint matchers (ADR-0047/
/// ADR-0048). Admin endpoints have NO resource context, so `owner`/`prop:` are
/// meaningless there; fail-closed: any empty, unknown, or unsupported token (an empty
/// `sub:` id included, as in `parse_reown_matchers`)
/// disables the feature entirely (`None`, with a `tracing::warn!` event on
/// stderr, conditional on `RESTACT_LOG`) — an admin
/// gate is never half-configured.
pub(crate) fn parse_admin_matchers(env_key: &str) -> Option<Vec<Subject>> {
    let raw = std::env::var(env_key).ok().filter(|s| !s.is_empty())?;
    parse_admin_value(env_key, &raw)
}

/// [`parse_admin_matchers`] over an already-read value; `env_key` only names it in the warning.
pub(crate) fn parse_admin_value(env_key: &str, raw: &str) -> Option<Vec<Subject>> {
    let tokens: Vec<String> = raw.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    let subs = parse_subjects(&tokens);
    let unsupported = subs.iter().any(|s| {
        matches!(s, Subject::Never(_) | Subject::Owner | Subject::Prop(_))
            || matches!(s, Subject::Sub(id) if id.is_empty())
    });
    if subs.is_empty() || unsupported {
        // Flattened onto one line (ADR-0100 B.6 site_pin.rs's raw-source
        // layout constraint) — the runtime bytes are unchanged, since a
        // `\`+newline continuation elides to the same string at compile
        // time as the equivalent single-line literal.
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_BOOT,
            "warning: {env_key}='{raw}' contains an empty/unsupported matcher (owner/prop:/an empty sub: id/unknown); the feature stays OFF"
        );
        None
    } else {
        Some(subs)
    }
}

/// `RESTACT_ADMIN_REOWN` (ADR-0111 D3): a comma-separated list of `sub:<id>` matchers ONLY.
/// The route is on only when the value is non-empty, every token is a `sub:` matcher, none is
/// `sub:anonymous`, and authentication is configured (an open host has one identity, so there is
/// nothing to recover). `Err` carries the reason, naming the offending token, for the boot line.
pub(crate) fn parse_reown_matchers(raw: Option<&str>, auth_configured: bool) -> Result<Vec<Subject>, String> {
    let Some(raw) = raw.filter(|s| !s.trim().is_empty()) else {
        return Err("RESTACT_ADMIN_REOWN unset".to_string());
    };
    let mut ids: Vec<String> = Vec::new();
    for tok in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        match tok.strip_prefix("sub:") {
            Some("anonymous") => {
                return Err(format!("'{tok}' is refused: sub:anonymous names no operator"));
            }
            Some(id) if !id.is_empty() => ids.push(tok.to_string()),
            _ => return Err(format!("'{tok}' is not a sub: matcher (only sub:<id> is accepted)")),
        }
    }
    if ids.is_empty() {
        return Err("RESTACT_ADMIN_REOWN names no sub: matcher".to_string());
    }
    if !auth_configured {
        return Err("authentication is not configured (an open host has one identity)".to_string());
    }
    Ok(parse_subjects(&ids))
}

/// One value of `RESTACT_CREATION_ALLOW` or `RESTACT_REGISTRATION_ALLOW` (ADR-0085 D8, ADR-0045): the matchers of the
/// admin lists, each with a value. Unset is `None`. A bad value is an error and never "unset", which would open
/// what the list closes. The reason names the variable and never the value.
pub(crate) fn parse_allow_list(
    var: &str,
    raw: Option<&std::ffi::OsStr>,
    auth_configured: bool,
) -> Result<Option<Vec<Subject>>, String> {
    let Some(raw) = raw else { return Ok(None) };
    let Some(raw) = raw.to_str() else { return Err(format!("{var} is not valid Unicode")) };
    let mut subs = Vec::new();
    for token in raw.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        let sub = Subject::parse(token);
        // A value with a space at either end would match nobody, so the slip is refused, not carried.
        let named = |v: &str| !v.is_empty() && v.trim() == v;
        let usable = match &sub {
            Subject::Public => true,
            Subject::Sub(id) => named(id) && id != "anonymous",
            Subject::Role(v) | Subject::Group(v) | Subject::Scope(v) => named(v),
            Subject::Claim(k, v) => named(k) && named(v),
            Subject::Owner
            | Subject::Prop(_)
            | Subject::Readers(_)
            | Subject::Never(_)
            | Subject::Inherited
            | Subject::Creator => false,
        };
        if !usable {
            return Err(format!(
                "{var} has an entry that is not one of sub:, role:, group:, scope:, claim:<name>=<value> or public \
                 (each with a value; owner, prop:, readers: and sub:anonymous are refused)"
            ));
        }
        subs.push(sub);
    }
    if subs.is_empty() {
        return Err(format!("{var} is empty"));
    }
    if !auth_configured {
        return Err(format!("{var} needs authentication configured: without it every caller is anonymous"));
    }
    Ok(Some(subs))
}

/// The list of a process boot has not judged (an isolation worker, a bare executor): a value it cannot use admits
/// nobody.
pub(crate) fn allow_list_or_nobody(var: &str, raw: Option<&std::ffi::OsStr>) -> Option<Vec<Subject>> {
    parse_allow_list(var, raw, true).unwrap_or_else(|_| Some(Vec::new()))
}

/// The authors whose verbs may run with another caller's authority: `RESTACT_TRUSTED_AUTHORS` (ADR-0227).
/// The default trusts nobody.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TrustedAuthors {
    /// The listed accounts, without the `sub:` prefix.
    subjects: Vec<String>,
    /// Verbs nobody signed in has written run too.
    seeded: bool,
}

/// What ADR-0227 reads of a verb: its owner, who wrote its code and what it was granted.
pub(crate) struct AuthorFacts<'a> {
    pub(crate) owner: &'a str,
    pub(crate) code_writer: CodeWriter,
    pub(crate) anonymous_code: bool,
    pub(crate) compose: bool,
    pub(crate) data: bool,
    pub(crate) event: bool,
    pub(crate) llm: bool,
    pub(crate) runs_as_owner: bool,
    pub(crate) native: bool,
    /// It verifies webhook signatures. Only the lists and `GET :verb/access` read this.
    pub(crate) verifies: bool,
}

/// The definition that runs in a calling frame, as the verbs it composes see it (ADR-0241 D2, D3).
#[derive(Clone, Debug, Default)]
pub(crate) struct CallingVerb {
    pub(crate) owner: String,
    pub(crate) code_writer: CodeWriter,
    pub(crate) anonymous_code: bool,
    pub(crate) native: bool,
}

impl CallingVerb {
    pub(crate) fn of(verb: &AuthorFacts<'_>) -> Self {
        Self {
            owner: verb.owner.to_string(),
            code_writer: verb.code_writer,
            anonymous_code: verb.anonymous_code,
            native: verb.native,
        }
    }

    /// Did its owner save the current code with full authority? `anonymous`'s code that no named account replaced
    /// counts as its own (ADR-0223 D3). A native verb has no saved code.
    pub(crate) fn owner_saved_in_full(&self) -> bool {
        !self.native && (self.code_writer == CodeWriter::OwnerFull || self.anonymous_code)
    }
}

impl TrustedAuthors {
    /// Does `verb` run as a signed-in principal who does not own it?
    pub(crate) fn runs_for_others(&self, verb: &AuthorFacts<'_>) -> bool {
        verb.runs_as_owner || !(verb.compose || verb.data || verb.event || verb.llm) || self.vouches_for(verb)
    }

    /// Is `verb`'s code vouched for, whatever it was granted: native, a listed author's own full write, or seeded
    /// where the list says so?
    fn vouches_for(&self, verb: &AuthorFacts<'_>) -> bool {
        verb.native
            || (verb.code_writer == CodeWriter::OwnerFull && self.subjects.iter().any(|s| s == verb.owner))
            || (self.seeded && verb.anonymous_code)
    }

    /// The configured list, as the boot line shows it.
    pub(crate) fn describe(&self) -> String {
        let mut entries: Vec<String> =
            self.subjects.iter().map(|s| format!("sub:{}", crate::egress::escape_field(s))).collect();
        if self.seeded {
            entries.push("seeded".to_string());
        }
        if entries.is_empty() {
            return "none".to_string();
        }
        entries.join(", ")
    }
}

/// The ADR-0227 D2 rule, for the call and for every list of verbs: may `verb` run as `principal`? A hook's root is
/// the call's own to exempt. No list trusts every author.
pub(crate) fn trusted_author_admits(
    list: Option<&TrustedAuthors>,
    principal: &Principal,
    verb: &AuthorFacts<'_>,
) -> bool {
    let Some(list) = list else { return true };
    principal.subject.as_deref().is_none_or(|s| s == verb.owner && verb.code_writer != CodeWriter::NotOwner)
        || list.runs_for_others(verb)
}

/// Must an operator choose before their own object write runs the accessor `verb` (ADR-0031)? Not for a native verb,
/// one they own and wrote, or one the list vouches for. Running with no grant or as its owner does not excuse it.
pub(crate) fn operator_must_choose(
    list: Option<&TrustedAuthors>,
    principal: &Principal,
    verb: &AuthorFacts<'_>,
) -> bool {
    let own = principal.subject.as_deref() == Some(verb.owner) && verb.code_writer != CodeWriter::NotOwner;
    !(verb.native || own || list.is_some_and(|l| l.vouches_for(verb)))
}

/// What an operator's object write is refused with at the edge and in the frame (ADR-0031). It names no owner or author.
pub(crate) fn accessor_choice_detail(route: &str) -> String {
    format!(
        "{route} is an accessor you do not own or did not write, so nothing ran. Repeat the request with \
         X-Restact-Operator-Exempt: run-accessor to run it, or, on PUT and DELETE, skip-accessor to act on the \
         stored object without it"
    )
}

/// Is `verb` named to `principal`? Its owner keeps sight of it, and a verb that verifies deliveries never meets the
/// rule (ADR-0227 D6).
pub(crate) fn trusted_author_lists(
    list: Option<&TrustedAuthors>,
    principal: &Principal,
    verb: &AuthorFacts<'_>,
) -> bool {
    verb.verifies || principal.subject.as_deref() == Some(verb.owner) || trusted_author_admits(list, principal, verb)
}

/// The value of `RESTACT_TRUSTED_AUTHORS` (ADR-0227 D1). Unset is `None`: every author is trusted. The reason names
/// the variable and never the value.
pub(crate) fn parse_author_list(
    raw: Option<&std::ffi::OsStr>,
    auth_configured: bool,
) -> Result<Option<TrustedAuthors>, String> {
    const VAR: &str = "RESTACT_TRUSTED_AUTHORS";
    let Some(raw) = raw else { return Ok(None) };
    let Some(raw) = raw.to_str() else { return Err(format!("{VAR} is not valid Unicode")) };
    let mut list = TrustedAuthors::default();
    if raw.trim() != "none" {
        for token in raw.split(',').map(str::trim) {
            match token.strip_prefix("sub:") {
                // A space after the colon would match nobody, so the slip is refused.
                Some(id) if !id.is_empty() && id.trim() == id && id != "anonymous" => {
                    list.subjects.push(id.to_string());
                }
                None if token == "seeded" => list.seeded = true,
                _ => {
                    return Err(format!(
                        "{VAR} is a comma-separated list of sub:<id> and seeded, or none alone; it has another or an \
                         empty entry (sub:anonymous is refused)"
                    ));
                }
            }
        }
    }
    if !auth_configured {
        return Err(format!("{VAR} needs authentication configured: without it every caller is anonymous"));
    }
    Ok(Some(list))
}

/// The list of a process boot has not judged (an isolation worker, a bare executor): a value it cannot use trusts
/// nobody.
pub(crate) fn trusted_authors_or_nobody(raw: Option<&std::ffi::OsStr>) -> Option<TrustedAuthors> {
    parse_author_list(raw, true).unwrap_or_else(|_| Some(TrustedAuthors::default()))
}

/// Does an operator allow list admit `p`? No list admits everybody.
pub(crate) fn allow_list_admits(list: Option<&[Subject]>, p: &Principal) -> bool {
    list.is_none_or(|l| l.iter().any(|s| s.matches(p, "")))
}

/// Storage scope of a declared data property.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PropScope {
    /// Stored on the concrete object the verb is invoked on (the default). Each entity
    /// instance has independent state.
    Instance,
    /// Stored on the object the property is DECLARED on (the definition
    /// pattern/ancestor) — one value shared across all instances.
    Shared,
}

impl PropScope {
    /// The wire token (`instance` or `shared`) used in declared properties.
    pub fn as_str(self) -> &'static str {
        match self {
            PropScope::Instance => "instance",
            PropScope::Shared => "shared",
        }
    }
    /// Parse a scope token; anything other than `shared` is `Instance`.
    // Infallible, so not the fallible `std::str::FromStr` contract.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s {
            "shared" => PropScope::Shared,
            _ => PropScope::Instance,
        }
    }
}

/// A per-property access list. Any matching subject in the list admits the
/// principal; an empty list denies (but the defaults below grant sensibly).
#[derive(Clone, Debug, PartialEq)]
pub struct PropAcl {
    /// Subjects allowed to read the property.
    pub read: Vec<Subject>,
    /// Subjects allowed to write the property.
    pub write: Vec<Subject>,
}

impl PropAcl {
    /// Whether the read ACL admits `principal` without consulting any row: a
    /// matcher that needs the object (`owner`, `prop:`) or a verb-policy-only one
    /// never counts, so a `true` here holds for every object the property could sit on.
    pub fn statically_admits_read(&self, principal: &Principal) -> bool {
        self.read.iter().any(|s| match s {
            Subject::Owner
            | Subject::Prop(_)
            | Subject::Readers(_)
            | Subject::Never(_)
            | Subject::Inherited
            | Subject::Creator => false,
            other => other.matches_ctx(principal, "", None),
        })
    }
    /// Whether the read ACL refuses `principal` on every object the property could sit on: no
    /// matcher needs the row (`owner`, `prop:`, `readers:`) and none admits the caller. The
    /// complement of both [`Self::statically_admits_read`] and a row-dependent answer.
    pub fn statically_denies_read(&self, principal: &Principal) -> bool {
        !self.read.iter().any(|s| matches!(s, Subject::Owner | Subject::Prop(_) | Subject::Readers(_)))
            && !self.statically_admits_read(principal)
    }
    /// Default: world-readable, owner-writable (mirrors the MOO verb default).
    pub fn default_acl() -> Self {
        Self { read: vec![Subject::Public], write: vec![Subject::Owner] }
    }
    /// The concrete object's instance attrs let a `prop:` matcher resolve
    /// (ADR-0042); pass `None` where no instance exists (`prop:` then denies).
    pub fn allows_read_ctx(&self, p: &Principal, owner: &str, attrs: Option<&crate::store::Attrs>) -> bool {
        self.read.iter().any(|s| s.matches_ctx(p, owner, attrs))
    }
    /// Whether the write ACL admits `p`; `attrs` and `owner` resolve `prop:` and `owner`
    /// matchers as for reads.
    pub fn allows_write_ctx(&self, p: &Principal, owner: &str, attrs: Option<&crate::store::Attrs>) -> bool {
        self.write.iter().any(|s| s.matches_ctx(p, owner, attrs))
    }
}

/// A declared data property on an object (data-properties profile, ADR-0020).
#[derive(Clone, Debug, PartialEq)]
pub struct PropertyDef {
    /// The property's name, unique within the object.
    pub name: String,
    /// Whether the value is held per object instance or once for the declaring object.
    pub scope: PropScope,
    /// Write-once: a write to an already-set value MUST fail.
    pub final_: bool,
    /// Optional declared type (advisory; e.g. "integer", "string").
    pub ty: Option<String>,
    /// Optional default value (any JSON value but null, ADR-0136 D7). When `inherit` is set this is the
    /// base-case fallback if no ancestor holds a value (ADR-0031).
    pub default: Option<serde_json::Value>,
    /// Value inheritance (ADR-0031). When true, reading a concrete object that
    /// lacks this property falls back to the nearest ANCESTOR object's stored
    /// value (walking the path hierarchy), then to `default`. When false (the
    /// default) the property never inherits a value, so plain REST is unaffected.
    /// Only meaningful for `instance` scope.
    pub inherit: bool,
    /// Who may read and write this property, checked on top of the object's own policy.
    pub acl: PropAcl,
}

impl PropertyDef {
    /// The declaration keeps its value from some reader: `shared`, or a read list without `public` (ADR-0222). A
    /// reserved name declares nothing.
    pub(crate) fn closed(&self) -> bool {
        !crate::wasm_exec::props::is_reserved_property(&self.name)
            && (self.scope == PropScope::Shared || !self.acl.read.contains(&Subject::Public))
    }
    /// Whether a stored member of this declaration can be part of an instance
    /// representation at all: `shared` state never is. The one scope clause behind
    /// both the per-row member gate and the static ordering gate.
    pub fn in_instance_representation(&self) -> bool {
        self.scope != PropScope::Shared
    }
    /// Whether a direct read would show this member to `principal` on EVERY row it
    /// could sit on, without consulting the row: instance scope AND a read ACL that
    /// statically admits the caller. A column that fails this orders as absent.
    pub fn statically_admits_member_read(&self, principal: &Principal) -> bool {
        self.in_instance_representation() && self.acl.statically_admits_read(principal)
    }
    /// Whether no row could show this member to `principal`: `shared` scope, or a read ACL that
    /// refuses the caller without consulting the row. Narrower than failing
    /// [`Self::statically_admits_member_read`], which also holds for a row-dependent ACL.
    pub fn statically_denies_member_read(&self, principal: &Principal) -> bool {
        !self.in_instance_representation() || self.acl.statically_denies_read(principal)
    }
}

/// A baseline object-level authorization policy (ADR-0031). Gates the bare-object
/// data plane (`GET`/`PUT`/`DELETE /act/<obj>`) at the OBJECT level, layered under
/// the per-property ACLs (ADR-0020) and, when a CRUD request dispatches to an
/// accessor verb, under that verb's `execute` policy. Stored as the reserved
/// `$policy` attribute; an object that stores none and takes none from above has
/// [`ObjectPolicy::unwritten`]. The `owner` matcher resolves against the object's `$owner`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectPolicy {
    pub read: Vec<Subject>,
    pub write: Vec<Subject>,
    pub delete: Vec<Subject>,
}

impl Default for ObjectPolicy {
    /// The owner alone for each action.
    fn default() -> Self {
        Self { read: vec![Subject::Owner], write: vec![Subject::Owner], delete: vec![Subject::Owner] }
    }
}

/// Whether an entry of one object `$policy` list admits `p`. Such a list holds no `readers:`.
pub(crate) fn list_admits(list: &[Subject], p: &Principal, owner: &str, attrs: Option<&crate::store::Attrs>) -> bool {
    list.iter().any(|s| s.matches_ctx(p, owner, attrs))
}

impl ObjectPolicy {
    /// The policy of an object that stores none and takes none from above (ADR-0226): an object nobody owns,
    /// or one `anonymous` owns, is public to read.
    pub(crate) fn unwritten(owner: &str) -> Self {
        let mut policy = Self::default();
        if owner == "anonymous" {
            policy.read = vec![Subject::Public];
        }
        policy
    }
    /// The gates take the object's own attrs (ADR-0042) so a `$policy` dimension
    /// may use a per-instance `prop:` matcher; pass `None` where no instance
    /// exists (`prop:` then denies). The attrs MUST be the same map
    /// `$policy`/`$owner` were read from.
    pub fn allows_read_ctx(&self, p: &Principal, owner: &str, attrs: Option<&crate::store::Attrs>) -> bool {
        self.read.iter().any(|s| s.matches_ctx(p, owner, attrs))
    }
    pub fn allows_write_ctx(&self, p: &Principal, owner: &str, attrs: Option<&crate::store::Attrs>) -> bool {
        changes_admit(&self.write, p, owner, attrs)
    }
    pub fn allows_delete_ctx(&self, p: &Principal, owner: &str, attrs: Option<&crate::store::Attrs>) -> bool {
        changes_admit(&self.delete, p, owner, attrs)
    }
}

/// The host-owned attribute on every object that startup seeding wrote with authentication configured (ADR-0193).
pub(crate) const SEEDED_ATTR: &str = "$seeded";

/// Is `p` a caller without a subject at a record that startup seeding marked? `anonymous` owns the record, yet `owner`
/// does not mean this caller where a change is decided.
pub(crate) fn closed_by_seeding(p: &Principal, attrs: &crate::store::Attrs) -> bool {
    p.is_anonymous() && !p.is_seeder() && attrs.contains_key(SEEDED_ATTR)
}

/// Whether a `create`, `write` or `delete` list of the record `attrs` admits `p`.
pub(crate) fn changes_admit(list: &[Subject], p: &Principal, owner: &str, attrs: Option<&crate::store::Attrs>) -> bool {
    let closed = attrs.is_some_and(|a| closed_by_seeding(p, a));
    list.iter().any(|s| !(closed && matches!(s, Subject::Owner)) && s.matches_ctx(p, owner, attrs))
}

/// Most entries one `publish` list holds (ADR-0223 D1).
const MAX_PUBLISH_ENTRIES: usize = 64;

/// The longest value in a `publish` entry, in bytes (ADR-0223 D1).
const MAX_PUBLISH_VALUE_BYTES: usize = 512;

/// One `publish` entry in the form it is stored and read back: as written, a route in discovery's spelling.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(untagged)]
pub enum PublishEntry {
    Text(String),
    Narrowed {
        code: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        verb: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        principal: Option<String>,
    },
}

/// Who one `publish` entry admits. A `code:` word is deliberately no [`Subject`], so every other list refuses it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Publisher {
    Principal(Subject),
    /// Code written by `author`, narrowed by the route it is deployed at, by who it runs as, or by both.
    Code {
        author: CodeAuthor,
        verb: Option<String>,
        principal: Option<Subject>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodeAuthor {
    Owner,
    Sub(String),
}

/// A validated `publish` list (ADR-0223 D1 to D4): 1 to 64 entries, as written and as resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishList {
    written: Vec<PublishEntry>,
    /// The entries resolved, in the order written.
    pub publishers: Vec<Publisher>,
}

/// A running verb, as a publish list judges it (ADR-0223 D2 to D4).
#[derive(Clone, Debug)]
pub(crate) struct Publishing {
    /// The principal the frame runs as.
    pub principal: Principal,
    /// The owner of the running definition.
    pub verb_owner: String,
    /// That owner wrote the running code. Never true for a native verb.
    pub owner_written: bool,
    /// The route the running definition is deployed at, in canonical spelling.
    pub route: String,
}

impl PublishList {
    /// Does an entry admit `who`, where `owner` and `attrs` are the governing record's (ADR-0223 D2 to D6)?
    pub(crate) fn admits(&self, who: &Publishing, owner: &str, attrs: Option<&crate::store::Attrs>) -> bool {
        // Each list a `prop:` name asks for is read once, however many entries name it.
        let asked: std::collections::BTreeSet<&str> = self.named_properties().collect();
        let named = attrs.map(|a| naming(&who.principal, asked.into_iter().filter_map(|name| a.get_key_value(name))));
        let principal = |m: &Subject| m.matches_ctx(&who.principal, owner, named.as_ref());
        self.publishers.iter().any(|entry| match entry {
            Publisher::Principal(m) => principal(m),
            Publisher::Code { author, verb, principal: runs_as } => {
                who.owner_written
                    && match author {
                        CodeAuthor::Owner => who.verb_owner == owner,
                        CodeAuthor::Sub(id) => who.verb_owner == *id,
                    }
                    && verb.as_ref().is_none_or(|v| *v == who.route)
                    && runs_as.as_ref().is_none_or(principal)
            }
        })
    }

    /// The properties its `prop:` matchers name, those that narrow a code entry included.
    pub(crate) fn named_properties(&self) -> impl Iterator<Item = &str> {
        self.publishers.iter().filter_map(|entry| match entry {
            Publisher::Principal(Subject::Prop(name))
            | Publisher::Code { principal: Some(Subject::Prop(name)), .. } => Some(name.as_str()),
            _ => None,
        })
    }

    /// The one validator, for `$policy.publish` and the host default alike. A refusal names the entry's place.
    pub fn from_value(v: &serde_json::Value) -> Result<Self, String> {
        let items = v.as_array().ok_or("publish must be a list")?;
        if items.is_empty() || items.len() > MAX_PUBLISH_ENTRIES {
            return Err(format!("publish must hold 1 to {MAX_PUBLISH_ENTRIES} entries, not {}", items.len()));
        }
        let mut list = Self { written: Vec::new(), publishers: Vec::new() };
        for (i, item) in items.iter().enumerate() {
            let (entry, publisher) = publish_entry(item).map_err(|e| format!("publish entry {}: {e}", i + 1))?;
            list.written.push(entry);
            list.publishers.push(publisher);
        }
        Ok(list)
    }

    /// What governs where no `$policy` has a list and the operator set none (ADR-0223 D5).
    pub fn builtin() -> Self {
        Self {
            written: vec![PublishEntry::Text("owner".into()), PublishEntry::Text("code:owner".into())],
            publishers: vec![
                Publisher::Principal(Subject::Owner),
                Publisher::Code { author: CodeAuthor::Owner, verb: None, principal: None },
            ],
        }
    }

    /// `RESTACT_EVENT_PUBLISH_DEFAULT` (ADR-0223 D5): a comma list of text entries, or a JSON array in the form
    /// `publish` takes.
    pub fn parse_default(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let value = if text.starts_with('[') {
            // Strict, so a repeated member is refused as on the data plane.
            crate::strict_json::from_slice(text.as_bytes()).map_err(|e| format!("not a JSON array: {e}"))?
        } else {
            serde_json::Value::Array(text.split(',').map(|s| s.trim().into()).collect())
        };
        Self::from_value(&value)
    }

    /// The default this process runs with. A value that does not parse is an error, never the built-in list.
    pub fn default_from_env() -> Result<Self, String> {
        let parsed = match std::env::var("RESTACT_EVENT_PUBLISH_DEFAULT") {
            Ok(text) => Self::parse_default(&text),
            Err(std::env::VarError::NotPresent) => Ok(Self::builtin()),
            Err(std::env::VarError::NotUnicode(_)) => Err("the value is not UTF-8".to_string()),
        };
        parsed.map_err(|e| format!("RESTACT_EVENT_PUBLISH_DEFAULT: {e}"))
    }
}

impl serde::Serialize for PublishList {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        serde::Serialize::serialize(&self.written, s)
    }
}

impl<'de> serde::Deserialize<'de> for PublishList {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = <serde_json::Value as serde::Deserialize>::deserialize(d)?;
        Self::from_value(&v).map_err(serde::de::Error::custom)
    }
}

/// Caller text quoted in a refusal: escaped and capped, so it can forge no log line.
fn quoted(text: &str) -> String {
    text.chars().flat_map(char::escape_default).take(64).collect()
}

fn bounded(value: &str) -> Result<&str, String> {
    if value.len() > MAX_PUBLISH_VALUE_BYTES {
        return Err(format!("a value is longer than {MAX_PUBLISH_VALUE_BYTES} bytes"));
    }
    Ok(value)
}

/// Whether `word` is `creator`, which only [`parse_change_list`] takes: anywhere else the refusal says to use `owner`.
pub(crate) fn is_creator_word(word: &str) -> bool {
    word.trim() == "creator"
}

/// A matcher as `write` reads it, refusing one that names nobody.
fn publish_principal(text: &str) -> Result<Subject, String> {
    if is_creator_word(text) {
        return Err("'creator' is not taken here; use 'owner'".to_string());
    }
    match Subject::parse(text) {
        Subject::Never(_) => Err(format!("'{}' is not a subject matcher", quoted(text))),
        subject if subject.has_blank_name() => Err(format!("'{}' has no name", quoted(text))),
        subject => Ok(subject),
    }
}

/// The author part of a code entry: `owner` or `sub:<id>`.
fn code_author(text: &str) -> Result<CodeAuthor, String> {
    match text.strip_prefix("sub:") {
        Some(id) if !id.trim().is_empty() => Ok(CodeAuthor::Sub(id.to_string())),
        _ if text == "owner" => Ok(CodeAuthor::Owner),
        _ => Err(format!("'{}' is not a code author (owner or sub:<id>)", quoted(text))),
    }
}

/// An entry's route in discovery's spelling. Only its form is judged: whether anything is deployed there would
/// reveal hidden verbs.
fn publish_route(route: &str) -> Result<String, String> {
    let (_, verb) = crate::wasm_exec::split_route(route);
    if !route.contains(':') || !crate::wasm_exec::is_verb_name(verb) || route.contains('*') {
        return Err(format!("'{}' is not one verb route (path:verbName, no '*')", quoted(route)));
    }
    let canonical = crate::registry::canonical_route(route);
    bounded(&canonical)?;
    Ok(canonical)
}

fn publish_entry(item: &serde_json::Value) -> Result<(PublishEntry, Publisher), String> {
    let members = match item {
        serde_json::Value::String(text) => {
            let publisher = match bounded(text)?.trim().strip_prefix("code:") {
                Some(author) => Publisher::Code { author: code_author(author)?, verb: None, principal: None },
                None => Publisher::Principal(publish_principal(text)?),
            };
            return Ok((PublishEntry::Text(text.clone()), publisher));
        }
        serde_json::Value::Object(members) => members,
        _ => return Err("an entry is a string or an object".into()),
    };
    if let Some(m) = members.keys().find(|k| !matches!(k.as_str(), "code" | "verb" | "principal")) {
        return Err(format!("unknown member '{}' (the members are code, verb and principal)", quoted(m)));
    }
    let value = |name: &str| match members.get(name) {
        None => Ok(None),
        Some(serde_json::Value::String(s)) if !s.is_empty() => bounded(s).map(Some),
        Some(_) => Err(format!("'{name}' must be a non-empty string")),
    };
    let code = value("code")?.ok_or("an object entry needs 'code'")?;
    let (verb, principal) = (value("verb")?, value("principal")?);
    if verb.is_none() && principal.is_none() {
        return Err("an object entry needs 'verb' or 'principal' beside 'code'".into());
    }
    let author = code_author(code)?;
    let verb = verb.map(publish_route).transpose()?;
    let matcher = principal.map(publish_principal).transpose()?;
    Ok((
        PublishEntry::Narrowed { code: code.to_string(), verb: verb.clone(), principal: principal.map(String::from) },
        Publisher::Code { author, verb, principal: matcher },
    ))
}

/// One normalized principal class for the accessor read-boundary comparison: what a matcher
/// admits, independent of any concrete caller.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum ReadAtom {
    Everyone,
    Anon,
    Sub(String),
    Role(String),
    Group(String),
    Scope(String),
    Claim(String, String),
}

/// Normalize a matcher list to atoms. `readers:` and `never` match no one here, `owner` is the
/// anonymous principal only for the anonymous owner (as `matches_ctx`), and `prop:` resolves
/// against `attrs` to every subject the value names.
pub(crate) fn read_atoms(subjects: &[Subject], owner: &str, attrs: Option<&crate::store::Attrs>) -> Vec<ReadAtom> {
    let mut atoms = Vec::with_capacity(subjects.len());
    for s in subjects {
        let one = match s {
            Subject::Public => Some(ReadAtom::Everyone),
            Subject::Owner if owner == "anonymous" => Some(ReadAtom::Anon),
            Subject::Owner => Some(ReadAtom::Sub(owner.to_string())),
            Subject::Sub(v) => Some(ReadAtom::Sub(v.clone())),
            Subject::Role(v) => Some(ReadAtom::Role(v.clone())),
            Subject::Group(v) => Some(ReadAtom::Group(v.clone())),
            Subject::Scope(v) => Some(ReadAtom::Scope(v.clone())),
            Subject::Claim(k, v) => Some(ReadAtom::Claim(k.clone(), v.clone())),
            Subject::Prop(n) => {
                let named = attrs.and_then(|a| a.get(n)).into_iter().flat_map(named_subjects);
                // A repeated name is dropped before it is copied.
                let mut seen = std::collections::HashSet::new();
                atoms.extend(named.filter(|v| seen.insert(*v)).map(|v| ReadAtom::Sub(v.to_string())));
                None
            }
            Subject::Readers(_) | Subject::Never(_) | Subject::Inherited | Subject::Creator => None,
        };
        atoms.extend(one);
    }
    atoms
}

/// Who could read an object at the instant it was deleted, and who could list it where a `list` decided, as
/// principal-independent atoms (ADR-0159 D1, ADR-0228). It rides an `onDelete` event so every delivery gate decides
/// without a store read.
#[derive(Debug, Clone)]
pub(crate) struct PreDeleteRead {
    read: Vec<ReadAtom>,
    /// `None` where listing follows reading.
    list: Option<Vec<ReadAtom>>,
    encoded: std::sync::OnceLock<String>,
}

// The memoized encoding is derived from the atoms, so equality ignores it.
impl PartialEq for PreDeleteRead {
    fn eq(&self, other: &Self) -> bool {
        self.read == other.read && self.list == other.list
    }
}
impl Eq for PreDeleteRead {}

/// The column form of one atom. A separate type keeps the stored shape independent of `ReadAtom`'s
/// layout, and `deny_unknown_fields` makes the decoder strict.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "t", rename_all = "lowercase", deny_unknown_fields)]
enum StoredAtom {
    Everyone,
    Anon,
    Sub { v: String },
    Role { v: String },
    Group { v: String },
    Scope { v: String },
    Claim { k: String, v: String },
}

impl From<&ReadAtom> for StoredAtom {
    fn from(a: &ReadAtom) -> Self {
        match a {
            ReadAtom::Everyone => Self::Everyone,
            ReadAtom::Anon => Self::Anon,
            ReadAtom::Sub(v) => Self::Sub { v: v.clone() },
            ReadAtom::Role(v) => Self::Role { v: v.clone() },
            ReadAtom::Group(v) => Self::Group { v: v.clone() },
            ReadAtom::Scope(v) => Self::Scope { v: v.clone() },
            ReadAtom::Claim(k, v) => Self::Claim { k: k.clone(), v: v.clone() },
        }
    }
}

impl From<StoredAtom> for ReadAtom {
    fn from(a: StoredAtom) -> Self {
        match a {
            StoredAtom::Everyone => Self::Everyone,
            StoredAtom::Anon => Self::Anon,
            StoredAtom::Sub { v } => Self::Sub(v),
            StoredAtom::Role { v } => Self::Role(v),
            StoredAtom::Group { v } => Self::Group(v),
            StoredAtom::Scope { v } => Self::Scope(v),
            StoredAtom::Claim { k, v } => Self::Claim(k, v),
        }
    }
}

/// The column form of a set that holds a `list` too; one without is the bare array of its readers.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredBoth {
    read: Vec<StoredAtom>,
    list: Vec<StoredAtom>,
}

/// `atoms` sorted, deduplicated and collapsed to `[Everyone]` when any atom is `Everyone`.
fn normalized(mut atoms: Vec<ReadAtom>) -> Vec<ReadAtom> {
    if atoms.contains(&ReadAtom::Everyone) {
        return vec![ReadAtom::Everyone];
    }
    atoms.sort();
    atoms.dedup();
    atoms
}

/// Whether some atom admits `p`; the same rules `Subject::matches_ctx` applies to the matchers the atoms came from.
fn atoms_admit(atoms: &[ReadAtom], p: &Principal) -> bool {
    atoms.iter().any(|a| match a {
        ReadAtom::Everyone => true,
        ReadAtom::Anon => p.subject.is_none(),
        ReadAtom::Sub(s) => p.subject.as_deref() == Some(s.as_str()),
        ReadAtom::Role(r) => p.roles.iter().any(|x| x == r),
        ReadAtom::Group(g) => p.groups.iter().any(|x| x == g),
        ReadAtom::Scope(s) => p.scopes.iter().any(|x| x == s),
        ReadAtom::Claim(k, v) => p.claims.get(k).is_some_and(|x| x == v),
    })
}

impl PreDeleteRead {
    /// The empty set: admits no one.
    pub(crate) fn deny_all() -> Self {
        Self::from_atoms(Vec::new())
    }
    /// A set over `atoms`, normalized, with no `list`.
    pub(crate) fn from_atoms(atoms: Vec<ReadAtom>) -> Self {
        Self { read: normalized(atoms), list: None, encoded: Default::default() }
    }
    /// The set with the `list` that decided beside its readers.
    pub(crate) fn with_list(self, list: Option<Vec<ReadAtom>>) -> Self {
        Self { list: list.map(normalized), encoded: Default::default(), ..self }
    }
    /// The atoms, in their normalized order.
    #[cfg(test)]
    pub(crate) fn atoms(&self) -> &[ReadAtom] {
        &self.read
    }
    /// Whether `p` could read the object.
    pub(crate) fn admits(&self, p: &Principal) -> bool {
        atoms_admit(&self.read, p)
    }
    /// Whether no `list` left `p` out; it says nothing of whether they could read.
    pub(crate) fn lists(&self, p: &Principal) -> bool {
        self.list.as_ref().is_none_or(|list| atoms_admit(list, p))
    }
    /// The strict JSON encoding stored in the PostgreSQL `event_log.pre_delete_read` column.
    /// Computed once per set: the event cap check and the PostgreSQL append both need it.
    pub(crate) fn encode(&self) -> &str {
        self.encoded.get_or_init(|| {
            let stored = |atoms: &[ReadAtom]| atoms.iter().map(StoredAtom::from).collect::<Vec<_>>();
            match &self.list {
                None => serde_json::to_string(&stored(&self.read)),
                Some(list) => serde_json::to_string(&StoredBoth { read: stored(&self.read), list: stored(list) }),
            }
            .unwrap_or_else(|_| "[]".to_string())
        })
    }
    /// The inverse of [`Self::encode`]; `None` for an unknown atom kind or any malformation.
    pub(crate) fn decode(s: &str) -> Option<Self> {
        let atoms = |stored: Vec<StoredAtom>| stored.into_iter().map(ReadAtom::from).collect();
        // serde would also take an array for the struct's fields by position.
        if !s.trim_start().starts_with('{') {
            return Some(Self::from_atoms(atoms(serde_json::from_str(s).ok()?)));
        }
        let both: StoredBoth = serde_json::from_str(s).ok()?;
        Some(Self::from_atoms(atoms(both.read)).with_list(Some(atoms(both.list))))
    }
}

/// Whether the object-read side `r` admits a principal the execute side `e` does not. With
/// `anonymous_only` (no authentication configured) the only principal is anonymous.
pub(crate) fn read_gap(r: &[ReadAtom], e: &[ReadAtom], anonymous_only: bool) -> bool {
    let e_all = e.contains(&ReadAtom::Everyone);
    if anonymous_only {
        let r_anon = r.iter().any(|a| matches!(a, ReadAtom::Everyone | ReadAtom::Anon));
        return r_anon && !e_all && !e.contains(&ReadAtom::Anon);
    }
    if e_all {
        return false;
    }
    // Both sides may hold a whole member list.
    let e: std::collections::HashSet<&ReadAtom> = e.iter().collect();
    r.iter().any(|a| !e.contains(a))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn principal(sub: Option<&str>, roles: &[&str], scopes: &[&str], claims: &[(&str, &str)]) -> Principal {
        Principal {
            subject: sub.map(String::from),
            roles: roles.iter().map(|s| s.to_string()).collect(),
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
            groups: Vec::new(),
            claims: claims.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            sub_scope: None,
            seeding: Default::default(),
        }
    }
    /// A principal carrying `groups`, for the `group:` matcher tests.
    fn principal_with_groups(sub: Option<&str>, groups: &[&str]) -> Principal {
        Principal {
            subject: sub.map(String::from),
            groups: groups.iter().map(|s| s.to_string()).collect(),
            ..Principal::default()
        }
    }
    fn anon() -> Principal {
        Principal::anonymous()
    }

    /// The one predicate behind both the ordering gate and the row filter's scope clause.
    #[test]
    fn statically_admits_member_read_truth_table() {
        let def = |scope, read| PropertyDef {
            name: "m".into(),
            scope,
            final_: false,
            ty: None,
            default: None,
            inherit: false,
            acl: PropAcl { read: vec![read], write: vec![Subject::Owner] },
        };
        let bob = principal(Some("bob"), &[], &[], &[]);
        assert!(def(PropScope::Instance, Subject::Public).statically_admits_member_read(&bob));
        assert!(
            !def(PropScope::Shared, Subject::Public).statically_admits_member_read(&bob),
            "shared is never instance-visible"
        );
        assert!(!def(PropScope::Instance, Subject::Owner).statically_admits_member_read(&bob), "owner needs the row");
        assert!(!def(PropScope::Shared, Subject::Owner).statically_admits_member_read(&bob));
        assert!(!def(PropScope::Instance, Subject::Never(String::new())).statically_admits_member_read(&bob));
        assert!(def(PropScope::Instance, Subject::Public).statically_admits_member_read(&anon()));
        // A refusal that never needs the row; a row-dependent ACL is neither admitted nor denied here.
        assert!(def(PropScope::Instance, Subject::Sub("alice".into())).statically_denies_member_read(&bob));
        assert!(def(PropScope::Instance, Subject::Never(String::new())).statically_denies_member_read(&bob));
        assert!(def(PropScope::Shared, Subject::Public).statically_denies_member_read(&bob));
        assert!(def(PropScope::Shared, Subject::Owner).statically_denies_member_read(&bob));
        assert!(!def(PropScope::Instance, Subject::Owner).statically_denies_member_read(&bob));
        assert!(!def(PropScope::Instance, Subject::Prop("p".into())).statically_denies_member_read(&bob));
        assert!(!def(PropScope::Instance, Subject::Public).statically_denies_member_read(&bob));
    }

    // ---- Subject::try_parse (strict management-path parse) ----------------
    /// `subject_parse_round_trip_and_fail_closed`: unknown prefixes fail closed
    ///
    /// `subject_matches_allow_and_deny_per_variant`: deny path
    #[test]
    fn subject_parsing_and_matching_matrix() {
        // Recognized matchers parse; unknown/malformed ones are rejected (None)
        // so the management path returns a 400 rather than storing a deny-all.
        for tok in ["public", "owner", "sub:a", "role:r", "group:g", "scope:s", "claim:k=v"] {
            assert!(Subject::try_parse(tok).is_some(), "{tok} should parse");
        }
        for bad in ["private", "claim:nodelim", "never", ""] {
            assert_eq!(Subject::try_parse(bad), None, "try_parse({bad:?})");
        }
        for tok in ["public", "owner", "sub:alice", "role:editor", "group:admins", "scope:write", "claim:dept=eng"] {
            assert_eq!(Subject::parse(tok).as_token(), tok, "round-trip {tok}");
        }
        // claim: without '=' fails closed
        for bad in ["claim:dept", "team:admins", "garbage"] {
            assert_eq!(Subject::parse(bad), Subject::Never(bad.to_string()), "fail-closed {bad}");
        }

        let owner = "alice";
        let p = principal(Some("bob"), &["editor"], &["write"], &[("dept", "eng")]);
        // public admits anyone; never admits no one
        assert!(Subject::Public.matches(&p, owner));
        assert!(!Subject::Never(String::new()).matches(&p, owner));
        // owner matcher compares against the resource owner
        assert!(!Subject::Owner.matches(&p, owner));
        assert!(Subject::Owner.matches(&principal(Some("alice"), &[], &[], &[]), owner));
        // sub / role / scope / claim — allow path
        assert!(Subject::Owner.matches(&anon(), "anonymous"));
        assert!(!Subject::Owner.matches(&anon(), "alice"));

        for (tok, expected) in [
            ("sub:bob", true),
            ("role:editor", true),
            ("scope:write", true),
            ("claim:dept=eng", true),
            ("sub:carol", false),
            ("role:admin", false),
            ("scope:read", false),
            ("claim:dept=sales", false),
            ("group:platform", false),
        ] {
            assert_eq!(Subject::parse(tok).matches(&p, owner), expected, "matcher {tok}");
        }
        // group — matches against Principal.groups
        let g = principal_with_groups(Some("dave"), &["platform", "oncall"]);
        assert!(Subject::parse("group:platform").matches(&g, owner));
        assert!(!Subject::parse("group:secops").matches(&g, owner));
    }

    // ---- Policy.allows (canonical matchers) -------------------------------
    /// `policy_execute_matcher_list_is_or_and_empty_denies`: execute admits role:editor OR role:admin; write admits a group.
    ///
    /// owner without the role is NOT admitted (the policy chose role-based execute)
    ///
    /// write:group:platform admits a caller carrying the group
    ///
    /// an empty list admits no one (default-deny)
    ///
    /// `anonymous_owner_admits_anonymous_caller`: The open default: an "anonymous"-owned verb treats anonymous callers
    /// as the owner (documented behavior).
    ///
    /// a NAMED caller is not the "anonymous" owner
    #[test]
    fn policy_allows_owner_execute_and_anonymous_owner() {
        // Default policy: write=[owner], read/execute=public.
        let pol = Policy::default_for("alice");
        assert!(pol.allows(Action::Write, &principal(Some("alice"), &[], &[], &[]), &NoReadersResolver).admits());
        assert!(!pol.allows(Action::Write, &principal(Some("bob"), &[], &[], &[]), &NoReadersResolver).admits());
        assert!(!pol.allows(Action::Write, &anon(), &NoReadersResolver).admits());
        // read/execute are public
        assert!(pol.allows(Action::Read, &anon(), &NoReadersResolver).admits());
        assert!(pol.allows(Action::Execute, &principal(Some("bob"), &[], &[], &[]), &NoReadersResolver).admits());

        // Execute OR list, group write, and empty default-deny.
        let role_pol = Policy {
            owner: "alice".to_string(),
            read: vec![Subject::Public],
            execute: vec![Subject::parse("role:editor"), Subject::parse("role:admin")],
            write: vec![Subject::parse("group:platform")],
        };
        assert!(role_pol
            .allows(Action::Execute, &principal(Some("bob"), &["editor"], &[], &[]), &NoReadersResolver)
            .admits());
        assert!(role_pol
            .allows(Action::Execute, &principal(Some("carol"), &["admin"], &[], &[]), &NoReadersResolver)
            .admits());
        assert!(!role_pol
            .allows(Action::Execute, &principal(Some("alice"), &[], &[], &[]), &NoReadersResolver)
            .admits());
        assert!(role_pol
            .allows(Action::Write, &principal_with_groups(Some("dave"), &["platform"]), &NoReadersResolver)
            .admits());
        assert!(!role_pol
            .allows(Action::Write, &principal_with_groups(Some("dave"), &["other"]), &NoReadersResolver)
            .admits());
        let denied = Policy { owner: "alice".to_string(), read: vec![], execute: vec![], write: vec![] };
        assert!(!denied.allows(Action::Read, &principal(Some("alice"), &[], &[], &[]), &NoReadersResolver).admits());

        // An "anonymous"-owned verb treats anonymous callers as the owner (the open default).
        let anon_owned = Policy::default_for("anonymous");
        assert!(anon_owned.allows(Action::Write, &anon(), &NoReadersResolver).admits());
        assert!(!anon_owned
            .allows(Action::Write, &principal(Some("alice"), &[], &[], &[]), &NoReadersResolver)
            .admits());
    }

    #[test]
    fn manage_action_is_implicit_owner_only_ignoring_write_grants() {
        // ADR-0060 D3: `Manage` is NOT a stored matcher list — it is the implicit
        // `[owner]` rule, so opening `write` to a grantee (even `public`) never
        // admits them to `Manage`.
        let pol = Policy {
            owner: "alice".to_string(),
            read: vec![Subject::Public],
            execute: vec![Subject::Public],
            write: vec![Subject::Public],
        };
        assert!(pol.allows(Action::Manage, &principal(Some("alice"), &[], &[], &[]), &NoReadersResolver).admits());
        assert!(!pol.allows(Action::Manage, &principal(Some("bob"), &[], &[], &[]), &NoReadersResolver).admits());
        assert!(!pol.allows(Action::Manage, &anon(), &NoReadersResolver).admits());
        // An anonymous-owned verb still admits an anonymous caller to Manage
        // (mirrors the `Owner` matcher's anonymous-owner special case).
        let anon_owned = Policy::default_for("anonymous");
        assert!(anon_owned.allows(Action::Manage, &anon(), &NoReadersResolver).admits());
    }

    #[test]
    fn a_publish_list_reads_a_member_list_once_however_many_entries_name_it() {
        use serde_json::json;
        let mut entries = vec![json!("prop:members"); MAX_PUBLISH_ENTRIES - 1];
        entries.push(json!({ "code": "owner", "principal": "prop:members" }));
        let list = PublishList::from_value(&json!(entries)).unwrap();
        let attrs = [("members".to_string(), json!(["bob", "erin"]))].into_iter().collect();
        for (name, admitted) in [("erin", true), ("carol", false)] {
            let who = Publishing {
                principal: principal(Some(name), &[], &[], &[]),
                verb_owner: "alice".into(),
                owner_written: true,
                route: "rooms/{id}:say".into(),
            };
            let start = LIST_READS.with(std::cell::Cell::get);
            assert_eq!(list.admits(&who, "alice", Some(&attrs)), admitted, "{name}");
            assert_eq!(LIST_READS.with(std::cell::Cell::get) - start, 1, "{name}");
        }
    }

    #[test]
    fn prop_matcher_admits_each_text_element_of_a_list() {
        use serde_json::json;
        let m = Subject::Prop("members".to_string());
        let with = |v: serde_json::Value| -> crate::store::Attrs { [("members".to_string(), v)].into_iter().collect() };
        let user = |s: &str| principal(Some(s), &[], &[], &[]);
        let list = with(json!(["bob", 5, ["carol"], {"dan": 1}, "anonymous", "group:team", "erin"]));

        for name in ["bob", "erin", "group:team"] {
            assert!(m.matches_ctx(&user(name), "alice", Some(&list)), "{name} is a text element");
        }
        for name in ["carol", "dan", "5", "team"] {
            assert!(!m.matches_ctx(&user(name), "alice", Some(&list)), "{name} is not a text element");
        }
        // An element is a subject, never a matcher, and an anonymous caller never matches.
        let member = principal_with_groups(Some("frank"), &["team"]);
        assert!(!m.matches_ctx(&member, "alice", Some(&list)));
        assert!(!m.matches_ctx(&anon(), "alice", Some(&list)));
        assert!(!m.matches_ctx(&user("bob"), "alice", None));
        for value in [json!([]), json!({"bob": "bob"}), json!(5), json!(true)] {
            assert!(!m.matches_ctx(&user("bob"), "alice", Some(&with(value.clone()))), "{value} names nobody");
        }

        let attrs = with(json!(["carol", "bob"]));
        let rule = ObjectPolicy { read: vec![m.clone()], write: vec![m.clone()], delete: vec![m.clone()] };
        let prop = PropAcl { read: vec![m.clone()], write: vec![m] };
        for (name, admitted) in [("bob", true), ("carol", true), ("dan", false)] {
            let p = user(name);
            let got = [
                rule.allows_read_ctx(&p, "alice", Some(&attrs)),
                rule.allows_write_ctx(&p, "alice", Some(&attrs)),
                rule.allows_delete_ctx(&p, "alice", Some(&attrs)),
                prop.allows_read_ctx(&p, "alice", Some(&attrs)),
                prop.allows_write_ctx(&p, "alice", Some(&attrs)),
            ];
            assert_eq!(got, [admitted; 5], "{name}: read, write, delete, property read, property write");
        }
    }

    #[test]
    fn prop_matcher_parsing_context_and_acls() {
        use std::collections::BTreeMap;
        assert_eq!(Subject::parse("prop:for"), Subject::Prop("for".to_string()));
        assert_eq!(Subject::parse("prop:for").as_token(), "prop:for");
        assert_eq!(Subject::parse("prop:owner-name_2"), Subject::Prop("owner-name_2".to_string()));
        assert!(Subject::try_parse("prop:for").is_some());
        // Reserved/system names and malformed arguments are unrepresentable.
        for bad in ["prop:$owner", "prop:", "prop:1abc", "prop:a b"] {
            assert_eq!(Subject::parse(bad), Subject::Never(bad.to_string()), "bad prop {bad}");
        }
        assert_eq!(Subject::try_parse("prop:$owner"), None);

        let m = Subject::parse("prop:for");
        let bob = principal(Some("bob"), &[], &[], &[]);
        let carol = principal(Some("carol"), &[], &[], &[]);
        let mut attrs = BTreeMap::new();
        attrs.insert("for".to_string(), serde_json::Value::from("bob".to_string()));
        // The named subject matches; others (and anonymous) do not.
        assert!(m.matches_ctx(&bob, "alice", Some(&attrs)));
        assert!(!m.matches_ctx(&carol, "alice", Some(&attrs)));
        assert!(!m.matches_ctx(&anon(), "alice", Some(&attrs)));
        // Missing attribute → no match (fail closed).
        assert!(!m.matches_ctx(&bob, "alice", Some(&BTreeMap::new())));
        // No instance context (the context-free `matches`) → no match.
        assert!(!m.matches(&bob, "alice"));
        // A text value is one subject: it is not split.
        let mut multi = BTreeMap::new();
        multi.insert("for".to_string(), serde_json::Value::from("bob,carol".to_string()));
        assert!(!m.matches_ctx(&bob, "alice", Some(&multi)));

        let acl = PropAcl { read: vec![Subject::parse("prop:for")], write: vec![Subject::Owner] };
        assert!(acl.allows_read_ctx(&bob, "alice", Some(&attrs)));
        assert!(!acl.allows_read_ctx(&carol, "alice", Some(&attrs)));
        // The context-free legacy gate stays fail-closed for prop: matchers.
        assert!(!acl.allows_read_ctx(&bob, "alice", None));
        let pol = ObjectPolicy {
            read: vec![Subject::parse("prop:for"), Subject::Owner],
            write: vec![Subject::Owner],
            delete: vec![Subject::Owner],
        };
        assert!(pol.allows_read_ctx(&bob, "alice", Some(&attrs)));
        assert!(!pol.allows_read_ctx(&carol, "alice", Some(&attrs)));
        assert!(pol.allows_read_ctx(&principal(Some("alice"), &[], &[], &[]), "alice", Some(&attrs)));
    }

    /// `object_policy_default_is_owner_only`: with no `$policy` an owned object is its owner's alone.
    ///
    /// read/write/delete: only the owner
    ///
    /// `object_policy_restrictive_read_and_role_write`: read:owner — owner sees it, others (incl. anon) do not
    ///
    /// write:role:editor — admits any caller carrying the role
    ///
    /// delete:public — anyone may delete
    #[test]
    fn prop_acl_and_object_policy_rules() {
        let alice = principal(Some("alice"), &[], &[], &[]);
        let bob = principal(Some("bob"), &[], &[], &[]);

        // PropAcl: default, empty deny, role-scoped write.
        let default_acl = PropAcl::default_acl();
        assert!(default_acl.allows_read_ctx(&anon(), "alice", None));
        assert!(default_acl.allows_write_ctx(&alice, "alice", None));
        assert!(!default_acl.allows_write_ctx(&bob, "alice", None));
        let empty_acl = PropAcl { read: vec![], write: vec![] };
        assert!(!empty_acl.allows_read_ctx(&alice, "alice", None));
        assert!(!empty_acl.allows_write_ctx(&alice, "alice", None));
        let role_acl = PropAcl { read: vec![Subject::Public], write: vec![Subject::parse("role:editor")] };
        assert!(role_acl.allows_write_ctx(&principal(Some("bob"), &["editor"], &[], &[]), "alice", None));
        assert!(!role_acl.allows_write_ctx(&principal(Some("bob"), &["viewer"], &[], &[]), "alice", None));

        // ObjectPolicy: default & restrictive.
        let def_pol = ObjectPolicy::default();
        assert!(def_pol.allows_read_ctx(&alice, "alice", None));
        assert!(!def_pol.allows_read_ctx(&anon(), "alice", None));
        assert!(!def_pol.allows_read_ctx(&bob, "alice", None));
        assert!(def_pol.allows_write_ctx(&alice, "alice", None));
        assert!(!def_pol.allows_write_ctx(&bob, "alice", None));
        assert!(def_pol.allows_delete_ctx(&alice, "alice", None));
        assert!(!def_pol.allows_delete_ctx(&anon(), "alice", None));

        let res_pol = ObjectPolicy {
            read: vec![Subject::Owner],
            write: vec![Subject::parse("role:editor")],
            delete: vec![Subject::Public],
        };
        assert!(res_pol.allows_read_ctx(&alice, "alice", None));
        assert!(!res_pol.allows_read_ctx(&anon(), "alice", None));
        assert!(res_pol.allows_write_ctx(&principal(Some("bob"), &["editor"], &[], &[]), "alice", None));
        assert!(!res_pol.allows_write_ctx(&principal(Some("bob"), &["viewer"], &[], &[]), "alice", None));
        assert!(res_pol.allows_delete_ctx(&anon(), "alice", None));
    }

    /// `readers_token_is_deny_all_in_the_shared_lenient_parser`: D7 "never evaluated outside verb policy": the shared lenient parser stays
    /// ignorant of `readers:`, so a token that reaches an object `$policy` or a
    /// property ACL out of band loads deny-all, never as an evaluable matcher.
    /// Must stay green: the guard against the shared parser
    /// learning `readers:` (recursion + widening on upgrade).
    ///
    /// `readers_token_in_admin_env_keeps_the_feature_off`: D7: `RESTACT_ADMIN_RESET=readers:x` must stay OFF with the warning, not
    /// enable the admin gate with a context-free matcher.
    ///
    /// `an_empty_sub_id_in_an_admin_list_keeps_the_feature_off`: An empty `sub:` id names nobody, so the admin list refuses it as `RESTACT_ADMIN_REOWN`
    /// does; a named subject and `sub:anonymous` (which is excluded later, at root scope) parse.
    #[test]
    fn readers_and_admin_list_fail_closed_rules() {
        let s = Subject::Readers("ws/a".to_string());
        let alice = principal(Some("alice"), &[], &[], &[]);
        assert!(!s.matches(&alice, "alice"), "even the owner: no resolver, no match");
        assert!(!s.matches_ctx(&alice, "alice", None));
        assert!(!s.matches(&anon(), "alice"));
        assert!(!s.matches_verb(&alice, "alice", &NoReadersResolver).admits());
        let pol = Policy { owner: "alice".into(), read: vec![s.clone()], execute: vec![s.clone()], write: vec![s] };
        assert!(!pol.allows(Action::Execute, &alice, &NoReadersResolver).admits());

        assert_eq!(Subject::parse("readers:ws/a"), Subject::Never("readers:ws/a".to_string()));
        assert_eq!(Subject::try_parse("readers:ws/a"), None);
        let subs = parse_subjects(&["readers:ws/a".to_string(), "owner".to_string()]);
        assert_eq!(subs[0], Subject::Never("readers:ws/a".to_string()));
        assert!(!subs[0].matches(&alice, "alice"));
        assert!(!subs[0].matches(&anon(), "alice"));

        // The value form, so no environment write; `parse_admin_matchers_reads_its_variable_and_fails_closed` covers the reader.
        const VAR: &str = "RESTACT_T9_READERS_ADMIN";
        assert!(parse_admin_value(VAR, "readers:x").is_none());
        assert!(parse_admin_value(VAR, "sub:alice,readers:x").is_none());
        assert!(parse_admin_value("X", "sub:").is_none());
        assert!(parse_admin_value("X", "sub:ops,sub:").is_none());
        assert!(parse_admin_value("X", "sub:ops").is_some());
        assert!(parse_admin_value("X", "role:admin,sub:ops").is_some());
    }

    /// `parse_admin_matchers` is what the boot path calls for each `RESTACT_ADMIN_*` variable: unset or empty
    /// leaves the feature off, a context-free or malformed matcher keeps it off, a valid list turns it on.
    /// The variable is written under the shared test env lock.
    #[test]
    fn parse_admin_matchers_reads_its_variable_and_fails_closed() {
        let _g = crate::tests::test_support::TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        const VAR: &str = "RESTACT_T9_READERS_ADMIN";
        std::env::remove_var(VAR);
        assert!(parse_admin_matchers(VAR).is_none(), "unset");
        std::env::set_var(VAR, "");
        assert!(parse_admin_matchers(VAR).is_none(), "empty");
        std::env::set_var(VAR, "readers:x");
        assert!(parse_admin_matchers(VAR).is_none(), "a readers matcher has no context here");
        std::env::set_var(VAR, "sub:alice,readers:x");
        assert!(parse_admin_matchers(VAR).is_none(), "one bad token disables the whole list");
        std::env::set_var(VAR, "sub:alice,role:ops");
        assert_eq!(parse_admin_matchers(VAR).map(|v| v.len()), Some(2), "a valid list parses");
        std::env::remove_var(VAR);
    }

    /// `object_binding_parse_defaults_to_implicit_and_round_trips`: The two recognized tokens.
    ///
    /// `auto-create` is not a mode: it parses as any other unrecognized value.
    ///
    /// Surrounding whitespace is tolerated.
    ///
    /// Unset, empty, or unrecognized → the backward-compatible default.
    #[test]
    fn object_binding_and_auth_configured_resolution() {
        use BindingReason::*;
        use ObjectBinding::*;
        for (input, want) in [
            (Some("implicit"), Implicit),
            (Some("auto-create"), Implicit),
            (Some("strict"), Strict),
            (Some("  strict "), Strict),
            (None, Implicit),
            (Some(""), Implicit),
            (Some("Strict"), Implicit),
            (Some("garbage"), Implicit),
        ] {
            assert_eq!(ObjectBinding::from_env_str(input), want, "from_env_str({input:?})");
        }
        // Token round-trips for the discovery advert.
        for m in [Implicit, Strict] {
            assert_eq!(ObjectBinding::from_env_str(Some(m.as_str())), m);
        }
        // Only `strict` gates deploy / cascade DELETE.
        assert!(!Implicit.is_coupled());
        assert!(Strict.is_coupled());

        assert!(!auth_configured(false, false, false));
        assert!(auth_configured(true, false, false));
        assert!(auth_configured(false, true, false));
        assert!(auth_configured(false, false, true));

        for (raw, auth, want) in [
            (None, false, (Implicit, UnsetAnonymous)),
            (Some(""), false, (Implicit, UnsetAnonymous)),
            (Some("  "), false, (Implicit, UnsetAnonymous)),
            (None, true, (Strict, UnsetAuthenticated)),
            (Some(""), true, (Strict, UnsetAuthenticated)),
            (Some("implicit"), false, (Implicit, Explicit)),
            (Some(" implicit "), true, (Implicit, Explicit)),
            (Some("strict"), false, (Strict, Explicit)),
            (Some("strict"), true, (Strict, Explicit)),
            (Some("Implicit"), false, (Implicit, UnrecognizedAnonymous)),
            (Some("bogus"), true, (Strict, UnrecognizedAuthenticated)),
            (Some("IMPLICIT"), true, (Strict, UnrecognizedAuthenticated)),
        ] {
            assert_eq!(resolve_object_binding(raw, auth), want, "resolve({raw:?}, {auth})");
        }
    }

    // ---- RESTACT_TRUSTED_AUTHORS (ADR-0227 D1)

    fn authors(value: &str, auth: bool) -> Result<Option<TrustedAuthors>, String> {
        parse_author_list(Some(value.as_ref()), auth)
    }

    #[test]
    fn trusted_authors_unset_is_off() {
        assert_eq!(parse_author_list(None, true), Ok(None));
        assert_eq!(parse_author_list(None, false), Ok(None), "without authentication too");
    }

    #[test]
    fn trusted_authors_accepts_subjects_the_word_seeded_and_none() {
        for value in ["sub:ci", "sub:ci,sub:alice", "seeded", "sub:ci,seeded", "seeded,sub:ci", "none"] {
            assert!(matches!(authors(value, true), Ok(Some(_))), "{value:?}: {:?}", authors(value, true));
        }
        assert_ne!(authors("none", true), authors("sub:ci", true), "the lists differ");
        assert_ne!(authors("sub:ci", true), authors("sub:ci,seeded", true), "the lists differ");
    }

    #[test]
    fn trusted_authors_refuses_every_other_value_and_names_the_variable() {
        let bad = [
            "",
            "none,sub:ci",
            "sub:ci,none",
            "none,seeded",
            "sub:anonymous",
            "sub:ci,sub:anonymous",
            "sub:",
            "sub:ci,sub:",
            "sub:ci,",
            "ci",
            "anonymous",
            "*",
            "public",
            "owner",
            "role:editor",
            "group:eng",
            "scope:deploy",
            "claim:dept=eng",
            "prop:author",
            "sub:ci,role:editor",
        ];
        let mut found = Vec::new();
        for value in bad {
            match authors(value, true) {
                Err(e) if e.contains("RESTACT_TRUSTED_AUTHORS") => {}
                other => found.push(format!("{value:?}: {other:?}")),
            }
        }
        assert!(found.is_empty(), "accepted, or refused without the variable's name:\n{}", found.join("\n"));
    }

    #[cfg(unix)]
    #[test]
    fn trusted_authors_refuses_a_value_that_is_not_text() {
        use std::os::unix::ffi::OsStrExt;
        let got = parse_author_list(Some(std::ffi::OsStr::from_bytes(b"sub:c\xff")), true);
        assert!(matches!(&got, Err(e) if e.contains("RESTACT_TRUSTED_AUTHORS")), "{got:?}");
    }

    #[test]
    fn trusted_authors_refuses_a_list_on_a_host_without_authentication() {
        for value in ["sub:ci", "seeded", "none"] {
            let got = authors(value, false);
            assert!(matches!(&got, Err(e) if e.contains("RESTACT_TRUSTED_AUTHORS")), "{value:?}: {got:?}");
        }
    }
}

/// Truth table for the accessor read-boundary comparison (`read_atoms`, `read_gap`).
#[cfg(test)]
mod read_gap_tests {
    use super::*;
    use ReadAtom::*;

    fn s(v: &str) -> String {
        v.to_string()
    }
    fn attrs(pairs: &[(&str, serde_json::Value)]) -> crate::store::Attrs {
        pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
    }
    fn atoms(subjects: &[Subject], owner: &str) -> Vec<ReadAtom> {
        read_atoms(subjects, owner, None)
    }

    #[test]
    fn read_atoms_names_each_text_element_of_a_list() {
        let p = [Subject::Prop(s("members"))];
        let a = attrs(&[("members", serde_json::json!(["bob", 7, ["dan"], "anonymous", "group:team"]))]);
        assert_eq!(read_atoms(&p, "alice", Some(&a)), vec![Sub(s("bob")), Sub(s("group:team"))]);
    }

    #[test]
    fn a_repeated_matcher_or_name_counts_once() {
        let words = |w: &[&str]| w.iter().map(|x| s(x)).collect::<Vec<_>>();
        assert_eq!(
            parse_subjects(&words(&["prop:m", "owner", "prop:m", "owner"])),
            vec![Subject::Prop(s("m")), Subject::Owner]
        );
        let a = attrs(&[("m", serde_json::json!(["bob", "", "bob", "", "eve"]))]);
        assert_eq!(
            read_atoms(&[Subject::Prop(s("m"))], "alice", Some(&a)),
            vec![Sub(s("bob")), Sub(s("")), Sub(s("eve"))]
        );
    }

    #[test]
    fn read_atoms_normalization_matrix() {
        let all = [
            Subject::Public,
            Subject::Sub(s("a")),
            Subject::Role(s("r")),
            Subject::Group(s("g")),
            Subject::Scope(s("sc")),
            Subject::Claim(s("k"), s("v")),
        ];
        assert_eq!(
            atoms(&all, "alice"),
            vec![Everyone, Sub(s("a")), Role(s("r")), Group(s("g")), Scope(s("sc")), Claim(s("k"), s("v"))]
        );
        assert_eq!(atoms(&[Subject::Owner], "anonymous"), vec![Anon]);
        assert_eq!(atoms(&[Subject::Owner], "alice"), vec![Sub(s("alice"))]);
        assert!(atoms(&[Subject::Never(String::new()), Subject::Readers(s("docs/1"))], "alice").is_empty());

        let p = [Subject::Prop(s("author"))];
        let a = attrs(&[("author", serde_json::json!("bob"))]);
        assert_eq!(read_atoms(&p, "alice", Some(&a)), vec![Sub(s("bob"))]);
        let n = attrs(&[("author", serde_json::json!(7))]);
        assert!(read_atoms(&p, "alice", Some(&n)).is_empty(), "a non-string attribute matches no one");
        let an = attrs(&[("author", serde_json::json!("anonymous"))]);
        assert!(read_atoms(&p, "alice", Some(&an)).is_empty(), "the reserved subject is never matched by prop:");
        assert!(read_atoms(&p, "alice", None).is_empty(), "no attribute map: matches no one");
        assert!(read_atoms(&p, "alice", Some(&attrs(&[]))).is_empty(), "an absent attribute matches no one");
    }

    #[test]
    fn read_gap_authenticated_universe_matrix() {
        for (r, e) in [
            (Everyone, Sub(s("alice"))),
            (Sub(s("bob")), Sub(s("alice"))),
            (Role(s("staff")), Sub(s("alice"))),
            (Group(s("g")), Role(s("g"))),
            (Scope(s("x")), Sub(s("x"))),
            (Claim(s("k"), s("v")), Claim(s("k"), s("w"))),
            (Anon, Sub(s("alice"))),
        ] {
            assert!(read_gap(std::slice::from_ref(&r), std::slice::from_ref(&e), false), "{r:?} over {e:?} must warn");
        }
        for a in
            [Everyone, Anon, Sub(s("alice")), Role(s("staff")), Group(s("g")), Scope(s("x")), Claim(s("k"), s("v"))]
        {
            assert!(!read_gap(std::slice::from_ref(&a), std::slice::from_ref(&a), false), "{a:?} covers itself");
        }
        let r = [Everyone, Sub(s("bob")), Role(s("staff")), Anon];
        assert!(!read_gap(&r, &[Everyone], false));
        assert!(!read_gap(&r, &[Sub(s("alice")), Everyone], false));

        let r2 = [Sub(s("alice")), Role(s("staff"))];
        assert!(read_gap(&r2, &[Sub(s("alice"))], false));
        assert!(!read_gap(&r2, &[Sub(s("alice")), Role(s("staff"))], false));

        assert!(!read_gap(&[], &[Sub(s("alice"))], false), "an unreadable object has nothing to leak");
        assert!(!read_gap(&[], &[], false));
        assert!(read_gap(&[Everyone], &[], false), "a never-executable accessor over a public read warns");

        // Claim aliasing over-warns by design.
        // E names claim:sub=alice while R names sub:alice: the same principal on a real IdP,
        // but the comparison is attribute-independent, so it warns. Pinned so a change is seen.
        assert!(read_gap(&[Sub(s("alice"))], &[Claim(s("sub"), s("alice"))], false));
        assert!(read_gap(&[Scope(s("x"))], &[Claim(s("scope"), s("x"))], false));
    }

    #[test]
    fn open_host_only_anonymous_exists() {
        // The owner of every verb is "anonymous" here, so E=[owner] holds Anon and admits all.
        assert!(!read_gap(&[Everyone], &[Anon], true));
        assert!(!read_gap(&[Anon], &[Anon], true));
        assert!(!read_gap(&[Everyone], &[Everyone], true));
        // A matcher no anonymous caller can satisfy does narrow, and is a real gap.
        assert!(read_gap(&[Everyone], &[Role(s("x"))], true));
        assert!(read_gap(&[Anon], &[Role(s("x"))], true));
        // An object read no anonymous caller can satisfy leaks nothing to the anonymous universe.
        assert!(!read_gap(&[Sub(s("bob"))], &[Role(s("x"))], true));
        assert!(!read_gap(&[Role(s("staff"))], &[Anon], true));
    }
}

/// ADR-0159 D1: the set an `onDelete` carries.
#[cfg(test)]
mod pre_delete_read_tests {
    use super::*;
    use ReadAtom::*;

    fn s(v: &str) -> String {
        v.to_string()
    }
    fn who(subject: Option<&str>) -> Principal {
        Principal { subject: subject.map(String::from), ..Default::default() }
    }
    fn every_kind() -> Vec<ReadAtom> {
        vec![
            Everyone,
            Anon,
            Sub(s("alice")),
            Sub(s("we\"ird\\ sub\u{e9}\u{1f600}")),
            Role(s("r")),
            Group(s("g")),
            Scope(s("sc")),
            Claim(s("k"), s("v=with=equals")),
        ]
    }

    #[test]
    fn set_normalization_and_admits() {
        let a = PreDeleteRead::from_atoms(vec![Sub(s("bob")), Role(s("r")), Sub(s("alice")), Sub(s("bob"))]);
        let b = PreDeleteRead::from_atoms(vec![Role(s("r")), Sub(s("alice")), Sub(s("bob"))]);
        assert_eq!(a, b, "order and duplicates do not matter");
        assert_eq!(a.atoms().len(), 3, "duplicates are dropped: {:?}", a.atoms());
        let all = PreDeleteRead::from_atoms(vec![Sub(s("bob")), Everyone, Role(s("r"))]);
        assert_eq!(all.atoms(), [Everyone], "any Everyone collapses the set");
        assert!(PreDeleteRead::deny_all().atoms().is_empty());

        let alice = who(Some("alice"));
        let with = Principal {
            subject: Some("dana".into()),
            roles: vec![s("r")],
            groups: vec![s("g")],
            scopes: vec![s("sc")],
            claims: [(s("k"), s("v"))].into_iter().collect(),
            ..Default::default()
        };
        let anon = who(None);
        let set = |a: ReadAtom| PreDeleteRead::from_atoms(vec![a]);
        assert!(set(Everyone).admits(&anon) && set(Everyone).admits(&alice), "Everyone admits all");
        assert!(set(Anon).admits(&anon) && !set(Anon).admits(&alice), "Anon admits only a principal with no subject");
        assert!(set(Sub(s("alice"))).admits(&alice) && !set(Sub(s("alice"))).admits(&with));
        assert!(set(Role(s("r"))).admits(&with) && !set(Role(s("r"))).admits(&alice));
        assert!(set(Group(s("g"))).admits(&with) && !set(Group(s("g"))).admits(&alice));
        assert!(set(Scope(s("sc"))).admits(&with) && !set(Scope(s("sc"))).admits(&alice));
        assert!(set(Claim(s("k"), s("v"))).admits(&with) && !set(Claim(s("k"), s("w"))).admits(&with));
        assert!(
            !PreDeleteRead::deny_all().admits(&anon) && !PreDeleteRead::deny_all().admits(&alice),
            "the empty set admits no one"
        );
        assert!(
            PreDeleteRead::from_atoms(vec![Sub(s("zed")), Role(s("r"))]).admits(&with),
            "some atom admitting is enough"
        );
    }

    /// `encode_decode_round_trips_every_atom_kind`: Every atom kind survives the column encoding.
    ///
    /// `decode_is_strict`: The decoder is strict: anything it cannot place is `None`, which the gate withholds.
    #[test]
    fn encode_decode_round_trip_and_strictness() {
        for atom in every_kind() {
            let set = PreDeleteRead::from_atoms(vec![atom.clone()]);
            assert_eq!(PreDeleteRead::decode(set.encode()), Some(set), "{atom:?} must survive the column");
        }
        let mixed = PreDeleteRead::from_atoms(every_kind().into_iter().filter(|a| *a != Everyone).collect());
        assert_eq!(PreDeleteRead::decode(mixed.encode()), Some(mixed.clone()), "a mixed set round-trips");
        assert_eq!(
            mixed.encode(),
            PreDeleteRead::from_atoms(mixed.atoms().iter().rev().cloned().collect()).encode(),
            "the encoding is canonical"
        );

        let valid = PreDeleteRead::from_atoms(vec![Sub(s("alice"))]).encode().to_string();
        assert!(PreDeleteRead::decode(&valid).is_some(), "control: a valid encoding decodes");
        assert_eq!(
            PreDeleteRead::decode("[]"),
            Some(PreDeleteRead::deny_all()),
            "the empty list is the deny-all set, not an absent one"
        );
        assert!(PreDeleteRead::decode(&valid[..valid.len() - 1]).is_none(), "truncated JSON");
        assert!(PreDeleteRead::decode(&format!("{valid}x")).is_none(), "trailing garbage");
        for bad in [
            "",
            "not json",
            "{}",
            "null",
            "42",
            "\"x\"",
            "[1]",
            "[null]",
            "[{}]",
            r#"[{"t":"bogus"}]"#,
            r#"[{"t":"bogus","v":"x"}]"#,
        ] {
            assert!(PreDeleteRead::decode(bad).is_none(), "{bad:?} must not decode");
        }
    }

    /// A set with a `list` says apart who could read and who could list, and keeps both through the column.
    #[test]
    fn a_list_is_kept_apart_from_the_readers() {
        let read = vec![Sub(s("bob")), Sub(s("dave"))];
        let plain = PreDeleteRead::from_atoms(read.clone());
        assert!(plain.encode().starts_with('['), "a set without a list is the bare array: {}", plain.encode());
        assert!(plain.lists(&who(Some("erin"))), "with no list nobody is left out by one");

        let both = plain.clone().with_list(Some(vec![Sub(s("erin")), Sub(s("bob"))]));
        for (name, reads, lists) in [("bob", true, true), ("dave", true, false), ("erin", false, true)] {
            let p = who(Some(name));
            assert_eq!((both.admits(&p), both.lists(&p)), (reads, lists), "{name}");
        }
        assert_ne!(both, plain);
        assert_eq!(PreDeleteRead::decode(both.encode()), Some(both.clone()), "both lists survive the column");
        let nobody = plain.clone().with_list(Some(Vec::new()));
        assert_eq!(PreDeleteRead::decode(nobody.encode()), Some(nobody.clone()), "an empty list is not an absent one");
        assert!(!nobody.lists(&who(Some("bob"))));

        for bad in [
            r#"{"read":[]}"#,
            r#"{"list":[]}"#,
            r#"{"read":[],"list":null}"#,
            r#"{"read":[],"list":[],"more":[]}"#,
            r#"{"read":[],"list":[{"t":"bogus"}]}"#,
            r#"[[],[]]"#,
        ] {
            assert!(PreDeleteRead::decode(bad).is_none(), "{bad:?} must not decode");
        }
    }
}
