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
    #[allow(dead_code)]
    Read,
    Execute,
    #[allow(dead_code)]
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
