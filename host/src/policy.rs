//! Authorization: the MOO simple-profile policy subset (ADR-0017, ADR-0007).
//!
//! A per-verb policy `{ owner, read, execute, write }` where each action's
//! visibility is `public` (anyone) or `owner` (the verb's owner). Evaluation is
//! default-deny: access is granted only if the action's visibility admits the
//! principal. The canonical rich-matcher policy can grow behind `allows()`.

use crate::auth::Principal;

/// Visibility of an action: open to everyone, or owner-only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Visibility {
    Public,
    Owner,
}

impl Visibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Visibility::Public => "public",
            Visibility::Owner => "owner",
        }
    }
    /// Parse a canonical visibility token, returning `None` for anything
    /// unrecognized. Use this on the untrusted policy-management path so a typo
    /// (`"Owner"`, `"private"`, …) is rejected rather than silently coerced.
    pub fn try_parse(s: &str) -> Option<Self> {
        match s {
            "public" => Some(Visibility::Public),
            "owner" => Some(Visibility::Owner),
            _ => None,
        }
    }

    /// Lenient parse for already-validated persisted records. Fails CLOSED:
    /// anything unrecognized is treated as `Owner` (the more restrictive value),
    /// never `Public`, so a corrupt record can't silently open a verb up.
    pub fn from_str(s: &str) -> Self {
        match s {
            "public" => Visibility::Public,
            _ => Visibility::Owner,
        }
    }
}

/// An action governed by policy. `Execute` is enforced on invoke; `Read`/`Write`
/// gate the verb-property management plane (read-code/write-code, Milestone F-1).
#[derive(Clone, Copy, Debug)]
pub enum Action {
    Read,
    Execute,
    Write,
}

/// Server-wide policy for how deploying a verb relates to the existence of the
/// object it binds to (ADR-0030). Selected by `RESTACT_OBJECT_BINDING`; advertised
/// in discovery as `service.objectBinding`. This is a *coupled vs decoupled* axis:
///
/// - `Implicit` (default): verbs and object data are independent planes — deploy
///   neither requires nor creates the object (today's behavior, the FaaS-style
///   model the protocol has always allowed).
/// - `AutoCreate`: the object is the primary entity that owns its verbs; deploying
///   a verb on a not-yet-existing object *materializes* an empty, caller-owned
///   object record.
/// - `Strict`: same coupling, but deploying a verb on a missing object is *refused*.
///
/// In both coupled modes deleting the object cascades to the verbs bound to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectBinding {
    Implicit,
    AutoCreate,
    Strict,
}

impl ObjectBinding {
    /// Parse the `RESTACT_OBJECT_BINDING` value. Unset or unrecognized → the
    /// backward-compatible `Implicit` (the caller may warn on an unrecognized
    /// non-empty token rather than silently coercing).
    pub fn from_env_str(s: Option<&str>) -> Self {
        match s.map(str::trim) {
            Some("auto-create") => ObjectBinding::AutoCreate,
            Some("strict") => ObjectBinding::Strict,
            _ => ObjectBinding::Implicit,
        }
    }
    /// The discovery / wire token.
    pub fn as_str(self) -> &'static str {
        match self {
            ObjectBinding::Implicit => "implicit",
            ObjectBinding::AutoCreate => "auto-create",
            ObjectBinding::Strict => "strict",
        }
    }
    /// Coupled modes treat the object as the entity that owns its verbs: the
    /// deploy-time gate applies and object DELETE cascades to bound verbs.
    pub fn is_coupled(self) -> bool {
        matches!(self, ObjectBinding::AutoCreate | ObjectBinding::Strict)
    }
}

/// A verb's authorization policy (MOO simple-profile subset).
#[derive(Clone, Debug)]
pub struct Policy {
    /// The owning subject; `"anonymous"` for a verb uploaded without auth.
    pub owner: String,
    pub read: Visibility,
    pub execute: Visibility,
    pub write: Visibility,
}

impl Policy {
    /// Default profile: owner-writable, publicly readable and executable.
    pub fn default_for(owner: &str) -> Self {
        Self {
            owner: owner.to_string(),
            read: Visibility::Public,
            execute: Visibility::Public,
            write: Visibility::Owner,
        }
    }

    fn is_owner(&self, p: &Principal) -> bool {
        match &p.subject {
            Some(s) => s == &self.owner,
            None => self.owner == "anonymous",
        }
    }

    fn visibility(&self, action: Action) -> Visibility {
        match action {
            Action::Read => self.read,
            Action::Execute => self.execute,
            Action::Write => self.write,
        }
    }

    /// Default-deny: granted only if the action's visibility admits `p`.
    pub fn allows(&self, action: Action, p: &Principal) -> bool {
        match self.visibility(action) {
            Visibility::Public => true,
            Visibility::Owner => self.is_owner(p),
        }
    }
}

// ---- canonical subject matchers (ADR-0007), used by per-property ACLs --------
//
// The verb `Policy` above stays the MOO public/owner subset. The data-properties
// profile (ADR-0020) needs finer control, so it uses the canonical subject
// vocabulary against the authenticated `Principal`. The engine is shared and
// could later upgrade verb policy.

/// One canonical authorization subject matcher.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Subject {
    /// Anyone (including anonymous).
    Public,
    /// The resource owner (the verb's `policy.owner`).
    Owner,
    /// A specific token subject (`sub:` claim).
    Sub(String),
    /// A role the token carries (`roles` claim).
    Role(String),
    /// An OAuth scope the token carries (`scope` claim).
    Scope(String),
    /// An arbitrary token claim equals a value (`claim:<k>=<v>`).
    Claim(String, String),
    /// A malformed/unknown matcher — admits no one (fail closed).
    Never,
}

impl Subject {
    /// Parse one matcher token: `public | owner | sub:<id> | role:<r> |
    /// scope:<s> | claim:<k>=<v>`. Anything else fails closed (`Never`).
    pub fn parse(s: &str) -> Subject {
        let s = s.trim();
        match s {
            "public" => Subject::Public,
            "owner" => Subject::Owner,
            _ => {
                if let Some(v) = s.strip_prefix("sub:") {
                    Subject::Sub(v.to_string())
                } else if let Some(v) = s.strip_prefix("role:") {
                    Subject::Role(v.to_string())
                } else if let Some(v) = s.strip_prefix("scope:") {
                    Subject::Scope(v.to_string())
                } else if let Some(v) = s.strip_prefix("claim:") {
                    match v.split_once('=') {
                        Some((k, val)) => Subject::Claim(k.to_string(), val.to_string()),
                        None => Subject::Never,
                    }
                } else {
                    Subject::Never
                }
            }
        }
    }

    /// Render back to the wire token form.
    pub fn as_token(&self) -> String {
        match self {
            Subject::Public => "public".to_string(),
            Subject::Owner => "owner".to_string(),
            Subject::Sub(s) => format!("sub:{s}"),
            Subject::Role(r) => format!("role:{r}"),
            Subject::Scope(s) => format!("scope:{s}"),
            Subject::Claim(k, v) => format!("claim:{k}={v}"),
            Subject::Never => "never".to_string(),
        }
    }

    /// Does this matcher admit `p`? `owner` is the resource owner's subject.
    pub fn matches(&self, p: &Principal, owner: &str) -> bool {
        match self {
            Subject::Public => true,
            Subject::Owner => match &p.subject {
                Some(s) => s == owner,
                None => owner == "anonymous",
            },
            Subject::Sub(id) => p.subject.as_deref() == Some(id.as_str()),
            Subject::Role(r) => p.roles.iter().any(|x| x == r),
            Subject::Scope(s) => p.scopes.iter().any(|x| x == s),
            Subject::Claim(k, v) => p.claims.get(k).map(|x| x == v).unwrap_or(false),
            Subject::Never => false,
        }
    }
}

/// Storage scope of a declared data property.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PropScope {
    /// Stored on the concrete object the verb is invoked on (default; today's
    /// behavior). Each entity instance has independent state.
    Instance,
    /// Stored on the object the property is DECLARED on (the definition
    /// pattern/ancestor) — one value shared across all instances.
    Shared,
}

impl PropScope {
    pub fn as_str(self) -> &'static str {
        match self {
            PropScope::Instance => "instance",
            PropScope::Shared => "shared",
        }
    }
    pub fn from_str(s: &str) -> Self {
        match s {
            "shared" => PropScope::Shared,
            _ => PropScope::Instance,
        }
    }
}

/// A per-property access list. Any matching subject in the list admits the
/// principal; an empty list denies (but the defaults below grant sensibly).
#[derive(Clone, Debug)]
pub struct PropAcl {
    pub read: Vec<Subject>,
    pub write: Vec<Subject>,
}

impl PropAcl {
    /// Default: world-readable, owner-writable (mirrors the MOO verb default).
    pub fn default_acl() -> Self {
        Self { read: vec![Subject::Public], write: vec![Subject::Owner] }
    }
    pub fn allows_read(&self, p: &Principal, owner: &str) -> bool {
        self.read.iter().any(|s| s.matches(p, owner))
    }
    pub fn allows_write(&self, p: &Principal, owner: &str) -> bool {
        self.write.iter().any(|s| s.matches(p, owner))
    }
}

/// A declared data property on an object (data-properties profile, ADR-0020).
#[derive(Clone, Debug)]
pub struct PropertyDef {
    pub name: String,
    pub scope: PropScope,
    /// Write-once: a write to an already-set value MUST fail.
    pub final_: bool,
    /// Optional declared type (advisory; e.g. "integer", "string").
    pub ty: Option<String>,
    /// Optional default value (string-encoded). When `inherit` is set this is the
    /// base-case fallback if no ancestor holds a value (ADR-0031).
    pub default: Option<String>,
    /// Value inheritance (ADR-0031). When true, reading a concrete object that
    /// lacks this property falls back to the nearest ANCESTOR object's stored
    /// value (walking the path hierarchy), then to `default`. When false (the
    /// default) the property never inherits a value — exactly today's behavior,
    /// so plain REST is unaffected. Only meaningful for `instance` scope.
    pub inherit: bool,
    pub acl: PropAcl,
}

/// A baseline object-level authorization policy (ADR-0031). Gates the bare-object
/// data plane (`GET`/`PUT`/`DELETE /v1/<obj>`) at the OBJECT level, layered under
/// the per-property ACLs (ADR-0020) and, when a CRUD request dispatches to an
/// accessor verb, under that verb's `execute` policy. Stored as the reserved
/// `$policy` attribute; absent → [`ObjectPolicy::default`], which reproduces the
/// pre-ADR-0031 behavior exactly (public read; owner write/delete, with
/// first-writer-owns). The `owner` matcher resolves against the object's `$owner`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectPolicy {
    pub read: Vec<Subject>,
    pub write: Vec<Subject>,
    pub delete: Vec<Subject>,
}

impl Default for ObjectPolicy {
    /// Today's behavior: world-readable, owner-writable, owner-deletable. With the
    /// default, the object-level gate is transparent (public read passes everyone;
    /// owner write/delete reproduces the first-writer-owns rule against `$owner`).
    fn default() -> Self {
        Self {
            read: vec![Subject::Public],
            write: vec![Subject::Owner],
            delete: vec![Subject::Owner],
        }
    }
}

impl ObjectPolicy {
    pub fn allows_read(&self, p: &Principal, owner: &str) -> bool {
        self.read.iter().any(|s| s.matches(p, owner))
    }
    pub fn allows_write(&self, p: &Principal, owner: &str) -> bool {
        self.write.iter().any(|s| s.matches(p, owner))
    }
    pub fn allows_delete(&self, p: &Principal, owner: &str) -> bool {
        self.delete.iter().any(|s| s.matches(p, owner))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn principal(sub: Option<&str>, roles: &[&str], scopes: &[&str], claims: &[(&str, &str)]) -> Principal {
        Principal {
            subject: sub.map(String::from),
            roles: roles.iter().map(|s| s.to_string()).collect(),
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
            claims: claims.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        }
    }
    fn anon() -> Principal {
        Principal::anonymous()
    }

    // ---- Visibility -------------------------------------------------------

    #[test]
    fn visibility_try_parse_is_strict() {
        assert_eq!(Visibility::try_parse("public"), Some(Visibility::Public));
        assert_eq!(Visibility::try_parse("owner"), Some(Visibility::Owner));
        // SEC-H3: unknown tokens must NOT parse (the management path turns these
        // into a 400 instead of silently coercing to public).
        assert_eq!(Visibility::try_parse("Owner"), None);
        assert_eq!(Visibility::try_parse("private"), None);
        assert_eq!(Visibility::try_parse(""), None);
        assert_eq!(Visibility::try_parse("public "), None);
    }

    #[test]
    fn visibility_from_str_fails_closed() {
        // SEC-H3: the lenient persisted-record parse must default to the MORE
        // restrictive value (Owner), never Public.
        assert_eq!(Visibility::from_str("public"), Visibility::Public);
        assert_eq!(Visibility::from_str("owner"), Visibility::Owner);
        assert_eq!(Visibility::from_str("garbage"), Visibility::Owner);
        assert_eq!(Visibility::from_str(""), Visibility::Owner);
    }

    // ---- Policy.allows (MOO public/owner) ---------------------------------

    #[test]
    fn policy_owner_action_is_owner_only() {
        let pol = Policy::default_for("alice"); // write = Owner
        assert!(pol.allows(Action::Write, &principal(Some("alice"), &[], &[], &[])));
        assert!(!pol.allows(Action::Write, &principal(Some("bob"), &[], &[], &[])));
        assert!(!pol.allows(Action::Write, &anon()));
        // read/execute are public
        assert!(pol.allows(Action::Read, &anon()));
        assert!(pol.allows(Action::Execute, &principal(Some("bob"), &[], &[], &[])));
    }

    #[test]
    fn anonymous_owner_admits_anonymous_caller() {
        // The open default: an "anonymous"-owned verb treats anonymous callers
        // as the owner (documented SEC-L4 behavior).
        let pol = Policy::default_for("anonymous");
        assert!(pol.allows(Action::Write, &anon()));
        // a NAMED caller is not the "anonymous" owner
        assert!(!pol.allows(Action::Write, &principal(Some("alice"), &[], &[], &[])));
    }

    // ---- Subject matchers (canonical, ADR-0007) ---------------------------

    #[test]
    fn subject_parse_round_trip_and_fail_closed() {
        for tok in ["public", "owner", "sub:alice", "role:editor", "scope:write", "claim:dept=eng"] {
            assert_eq!(Subject::parse(tok).as_token(), tok);
        }
        // claim: without '=' fails closed
        assert_eq!(Subject::parse("claim:dept"), Subject::Never);
        // unknown prefixes fail closed
        assert_eq!(Subject::parse("group:admins"), Subject::Never);
        assert_eq!(Subject::parse("garbage"), Subject::Never);
    }

    #[test]
    fn subject_matches_allow_and_deny_per_variant() {
        let owner = "alice";
        let p = principal(Some("bob"), &["editor"], &["write"], &[("dept", "eng")]);
        // public admits anyone; never admits no one
        assert!(Subject::Public.matches(&p, owner));
        assert!(!Subject::Never.matches(&p, owner));
        // owner matcher compares against the resource owner
        assert!(!Subject::Owner.matches(&p, owner));
        assert!(Subject::Owner.matches(&principal(Some("alice"), &[], &[], &[]), owner));
        // sub / role / scope / claim — allow path
        assert!(Subject::parse("sub:bob").matches(&p, owner));
        assert!(Subject::parse("role:editor").matches(&p, owner));
        assert!(Subject::parse("scope:write").matches(&p, owner));
        assert!(Subject::parse("claim:dept=eng").matches(&p, owner));
        // deny path
        assert!(!Subject::parse("sub:carol").matches(&p, owner));
        assert!(!Subject::parse("role:admin").matches(&p, owner));
        assert!(!Subject::parse("scope:read").matches(&p, owner));
        assert!(!Subject::parse("claim:dept=sales").matches(&p, owner));
    }

    #[test]
    fn owner_matcher_treats_anonymous_owner() {
        assert!(Subject::Owner.matches(&anon(), "anonymous"));
        assert!(!Subject::Owner.matches(&anon(), "alice"));
    }

    // ---- PropAcl ----------------------------------------------------------

    #[test]
    fn prop_acl_default_is_world_read_owner_write() {
        let acl = PropAcl::default_acl();
        assert!(acl.allows_read(&anon(), "alice"));
        assert!(acl.allows_write(&principal(Some("alice"), &[], &[], &[]), "alice"));
        assert!(!acl.allows_write(&principal(Some("bob"), &[], &[], &[]), "alice"));
    }

    #[test]
    fn prop_acl_empty_list_denies() {
        let acl = PropAcl { read: vec![], write: vec![] };
        assert!(!acl.allows_read(&principal(Some("alice"), &[], &[], &[]), "alice"));
        assert!(!acl.allows_write(&principal(Some("alice"), &[], &[], &[]), "alice"));
    }

    // ---- ObjectBinding (ADR-0030) ----------------------------------------

    #[test]
    fn object_binding_parse_defaults_to_implicit_and_round_trips() {
        // The three recognized tokens.
        assert_eq!(ObjectBinding::from_env_str(Some("implicit")), ObjectBinding::Implicit);
        assert_eq!(ObjectBinding::from_env_str(Some("auto-create")), ObjectBinding::AutoCreate);
        assert_eq!(ObjectBinding::from_env_str(Some("strict")), ObjectBinding::Strict);
        // Surrounding whitespace is tolerated.
        assert_eq!(ObjectBinding::from_env_str(Some("  strict ")), ObjectBinding::Strict);
        // Unset, empty, or unrecognized → the backward-compatible default.
        assert_eq!(ObjectBinding::from_env_str(None), ObjectBinding::Implicit);
        assert_eq!(ObjectBinding::from_env_str(Some("")), ObjectBinding::Implicit);
        assert_eq!(ObjectBinding::from_env_str(Some("Strict")), ObjectBinding::Implicit);
        assert_eq!(ObjectBinding::from_env_str(Some("garbage")), ObjectBinding::Implicit);
        // Token round-trips for the discovery advert.
        for m in [ObjectBinding::Implicit, ObjectBinding::AutoCreate, ObjectBinding::Strict] {
            assert_eq!(ObjectBinding::from_env_str(Some(m.as_str())), m);
        }
        // Only the two coupled modes gate deploy / cascade DELETE.
        assert!(!ObjectBinding::Implicit.is_coupled());
        assert!(ObjectBinding::AutoCreate.is_coupled());
        assert!(ObjectBinding::Strict.is_coupled());
    }

    // ---- ObjectPolicy (ADR-0031) -----------------------------------------

    #[test]
    fn object_policy_default_reproduces_todays_behavior() {
        // Default = public read, owner write, owner delete — so the object-level
        // gate is transparent until someone sets a restrictive $policy.
        let pol = ObjectPolicy::default();
        let alice = principal(Some("alice"), &[], &[], &[]);
        let bob = principal(Some("bob"), &[], &[], &[]);
        // read: anyone (incl. anonymous)
        assert!(pol.allows_read(&anon(), "alice"));
        assert!(pol.allows_read(&bob, "alice"));
        // write/delete: only the owner
        assert!(pol.allows_write(&alice, "alice"));
        assert!(!pol.allows_write(&bob, "alice"));
        assert!(pol.allows_delete(&alice, "alice"));
        assert!(!pol.allows_delete(&anon(), "alice"));
    }

    #[test]
    fn object_policy_restrictive_read_and_role_write() {
        let pol = ObjectPolicy {
            read: vec![Subject::Owner],
            write: vec![Subject::parse("role:editor")],
            delete: vec![Subject::Public],
        };
        let alice = principal(Some("alice"), &[], &[], &[]);
        // read:owner — owner sees it, others (incl. anon) do not
        assert!(pol.allows_read(&alice, "alice"));
        assert!(!pol.allows_read(&anon(), "alice"));
        // write:role:editor — admits any caller carrying the role
        assert!(pol.allows_write(&principal(Some("bob"), &["editor"], &[], &[]), "alice"));
        assert!(!pol.allows_write(&principal(Some("bob"), &["viewer"], &[], &[]), "alice"));
        // delete:public — anyone may delete
        assert!(pol.allows_delete(&anon(), "alice"));
    }

    #[test]
    fn prop_acl_role_scoped_write() {
        let acl = PropAcl {
            read: vec![Subject::Public],
            write: vec![Subject::parse("role:editor")],
        };
        assert!(acl.allows_write(&principal(Some("bob"), &["editor"], &[], &[]), "alice"));
        assert!(!acl.allows_write(&principal(Some("bob"), &["viewer"], &[], &[]), "alice"));
    }
}
