//! Every declaration that applies to one property of one object, as one rule (ADR-0220). The fields are private and
//! no method hands out a list or one declaration's access list, so no caller can check one and miss the others.

use std::sync::Arc;

use super::{rank, render_path, Seg};
use crate::auth::Principal;
use crate::policy::{PropScope, PropertyDef, Subject};
use crate::store::Attrs;

/// The rule in effect for one property name at one object: the declarations at the nearest level that declares it.
pub(crate) struct PropertyRule {
    /// The most specific declaration of the winning scope.
    chosen: Arc<PropertyDef>,
    /// The rest of the level, both scopes.
    others: Vec<Arc<PropertyDef>>,
    final_: bool,
    /// `None` = instance scope.
    shared: Option<Box<SharedHome>>,
}

/// Where a shared value lives, and the verb owner behind each list.
struct SharedHome {
    def_path: String,
    /// `owners[0]` is the chosen declaration's, then one per entry of `others`.
    owners: Vec<String>,
}

impl PropertyRule {
    pub(crate) fn name(&self) -> &str {
        &self.chosen.name
    }

    pub(crate) fn is_shared(&self) -> bool {
        self.shared.is_some()
    }

    /// The definition path the shared value lives on; `None` for an instance-scoped rule.
    pub(crate) fn shared_path(&self) -> Option<&str> {
        self.shared.as_ref().map(|h| h.def_path.as_str())
    }

    /// Write-once if any declaration says so.
    pub(crate) fn is_final(&self) -> bool {
        self.final_
    }

    /// An instance-scoped value that falls back to an ancestor's.
    pub(crate) fn inherits(&self) -> bool {
        self.shared.is_none() && self.chosen.inherit
    }

    /// The declared default, whatever [`Self::inherits`] says.
    pub(crate) fn default_value(&self) -> Option<&serde_json::Value> {
        self.chosen.default.as_ref()
    }

    /// Every read list admits `p`. `object_owner` is what `owner` names for an instance value; a shared one
    /// resolves it to each list's own verb owner. `attrs` resolve `prop:`.
    pub(crate) fn admits_read(&self, p: &Principal, object_owner: &str, attrs: &Attrs) -> bool {
        self.every(object_owner, |d, owner| d.acl.allows_read_ctx(p, owner, Some(attrs)))
    }

    /// [`Self::admits_read`] for the write lists.
    pub(crate) fn admits_write(&self, p: &Principal, object_owner: &str, attrs: &Attrs) -> bool {
        self.every(object_owner, |d, owner| d.acl.allows_write_ctx(p, owner, Some(attrs)))
    }

    /// Whether a stored member is part of the object's representation for `p`: `shared` state never is.
    pub(crate) fn admits_member_read(&self, p: &Principal, object_owner: &str, attrs: &Attrs) -> bool {
        self.shared.is_none() && self.admits_read(p, object_owner, attrs)
    }

    /// The `x` of every `prop:x` in every read list.
    pub(crate) fn read_prop_names(&self) -> impl Iterator<Item = &str> {
        self.declarations().flat_map(|d| &d.acl.read).filter_map(|s| match s {
            Subject::Prop(x) => Some(x.as_str()),
            _ => None,
        })
    }

    fn declarations(&self) -> impl Iterator<Item = &Arc<PropertyDef>> {
        std::iter::once(&self.chosen).chain(&self.others)
    }

    fn every(&self, object_owner: &str, admits: impl Fn(&PropertyDef, &str) -> bool) -> bool {
        self.declarations().enumerate().all(|(i, d)| {
            let owner = self.shared.as_ref().map_or(object_owner, |h| h.owners[i].as_str());
            admits(d, owner)
        })
    }

    /// One declaration on the root, built as resolution builds it.
    #[cfg(test)]
    pub(crate) fn of(def: PropertyDef, verb_owner: &str) -> Self {
        let def = Arc::new(def);
        let mut level = Level::new();
        level.add(Candidate { def: &def, path: &[], verb: "test", owner: verb_owner, is_native: false });
        level.finish().expect("one candidate")
    }

    #[cfg(test)]
    pub(crate) fn chosen_def(&self) -> &Arc<PropertyDef> {
        &self.chosen
    }
}

/// One declaration that may apply, borrowed from a registry entry under its read lock.
pub(super) struct Candidate<'a> {
    pub(super) def: &'a Arc<PropertyDef>,
    pub(super) path: &'a [Seg],
    pub(super) verb: &'a str,
    pub(super) owner: &'a str,
    pub(super) is_native: bool,
}

impl Candidate<'_> {
    /// Whether this declaration gives the rule its type, default and inheritance over `other`: an instance scope
    /// first, then the more specific pattern, a native over an upload, the smaller verb name (never write order,
    /// which differs between nodes).
    fn outranks(&self, other: &Self) -> bool {
        let instance = |c: &Self| c.def.scope != PropScope::Shared;
        instance(self)
            .cmp(&instance(other))
            .then_with(|| rank(self.path).cmp(&rank(other.path)))
            .then_with(|| self.is_native.cmp(&other.is_native))
            .then_with(|| other.verb.cmp(self.verb))
            .is_gt()
    }
}

/// The declarations of one name at the deepest level offered so far. The caller offers only patterns that match
/// the object or an ancestor, so equal depth is the same level.
pub(super) struct Level<'a> {
    depth: usize,
    first: Option<Candidate<'a>>,
    more: Vec<Candidate<'a>>,
}

impl<'a> Level<'a> {
    pub(super) fn new() -> Self {
        Level { depth: 0, first: None, more: Vec::new() }
    }

    pub(super) fn add(&mut self, c: Candidate<'a>) {
        let depth = c.path.len();
        match &self.first {
            Some(_) if depth < self.depth => {}
            Some(_) if depth == self.depth => self.more.push(c),
            _ => {
                self.depth = depth;
                self.first = Some(c);
                self.more.clear();
            }
        }
    }

    pub(super) fn finish(self) -> Option<PropertyRule> {
        let mut chosen = self.first?;
        let mut rest = self.more;
        for c in &mut rest {
            if c.outranks(&chosen) {
                std::mem::swap(c, &mut chosen);
            }
        }
        let shared = (chosen.def.scope == PropScope::Shared).then(|| {
            let owners = std::iter::once(&chosen).chain(&rest).map(|c| c.owner.to_string()).collect();
            Box::new(SharedHome { def_path: render_path(chosen.path), owners })
        });
        Some(PropertyRule {
            final_: chosen.def.final_ || rest.iter().any(|c| c.def.final_),
            chosen: chosen.def.clone(),
            others: rest.iter().map(|c| c.def.clone()).collect(),
            shared,
        })
    }
}
