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
    pub fn from_str(s: &str) -> Self {
        match s {
            "owner" => Visibility::Owner,
            _ => Visibility::Public,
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
    /// Optional default value (string-encoded).
    pub default: Option<String>,
    pub acl: PropAcl,
}
