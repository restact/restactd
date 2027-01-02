//! Every declaration that applies to one property of one object, as one rule (ADR-0220). The fields are private and
//! no method hands out a list or one declaration's access list, so no caller can check one and miss the others.

use std::num::NonZeroU32;
use std::sync::Arc;

use super::{rank, render_path, Seg};
use crate::auth::Principal;
use crate::policy::{PropScope, PropertyDef, Subject};
use crate::store::{value_size, Attrs};

/// What a rule refuses a write for, in the order it asks (ADR-0238).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    List,
    Final,
    Size(NonZeroU32),
}

impl Refused {
    /// The refusal's words: the property and its limit, never the size of the value or whose declaration it is.
    pub(crate) fn detail(self, name: &str) -> String {
        match self {
            Refused::List => format!("may not write property '{name}'"),
            Refused::Final => format!("property '{name}' is final (write-once) and already set"),
            Refused::Size(max) => format!("property '{name}' takes at most {max} bytes"),
        }
    }
}

/// The rule in effect for one property name at one object: the declarations at the nearest level that declares it.
#[cfg_attr(test, derive(Debug, PartialEq))]
pub(crate) struct PropertyRule {
    /// The most specific declaration of the winning scope.
    chosen: Arc<PropertyDef>,
    /// The rest of the level, both scopes.
    others: Vec<Arc<PropertyDef>>,
    final_: bool,
    /// The smallest `maxBytes` of the level.
    max_bytes: Option<NonZeroU32>,
    /// `None` = instance scope.
    shared: Option<Box<SharedHome>>,
}

/// Where a shared value lives, and the verb owner behind each list.
#[cfg_attr(test, derive(Debug, PartialEq))]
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

    /// The whole rule for one write, so no write path asks for one part and misses another: every write list, then
    /// `final`, then the size. `set` says a value is already stored; `value` is `None` for a removal.
    pub(crate) fn check_write(
        &self,
        p: &Principal,
        object_owner: &str,
        attrs: &Attrs,
        set: bool,
        value: Option<&serde_json::Value>,
    ) -> Result<(), Refused> {
        if !self.every(object_owner, |d, owner| d.acl.allows_write_ctx(p, owner, Some(attrs))) {
            return Err(Refused::List);
        }
        if self.final_ && set {
            return Err(Refused::Final);
        }
        match self.max_bytes.zip(value) {
            Some((max, v)) if value_size(v) > max.get() as usize => Err(Refused::Size(max)),
            _ => Ok(()),
        }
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

/// The rule for `name` among rules sorted by name; `None` = undeclared.
pub(crate) fn rule_named<'a>(sorted: &'a [PropertyRule], name: &str) -> Option<&'a PropertyRule> {
    sorted.binary_search_by(|r| r.name().cmp(name)).ok().map(|i| &sorted[i])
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

    /// A deeper level already declares the name, so nothing at `depth` applies.
    pub(super) fn closed_to(&self, depth: usize) -> bool {
        self.first.is_some() && depth < self.depth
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
            max_bytes: std::iter::once(&chosen).chain(&rest).filter_map(|c| c.def.max_bytes).min(),
            chosen: chosen.def.clone(),
            others: rest.iter().map(|c| c.def.clone()).collect(),
            shared,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::PropAcl;

    fn def(scope: PropScope, default: &str, read: &[&str]) -> Arc<PropertyDef> {
        Arc::new(PropertyDef {
            name: "p".into(),
            scope,
            final_: false,
            ty: None,
            default: Some(default.into()),
            max_bytes: None,
            inherit: false,
            acl: PropAcl {
                read: read.iter().map(|s| Subject::parse(s)).collect(),
                write: read.iter().map(|s| Subject::parse(s)).collect(),
            },
        })
    }

    fn at<'a>(def: &'a Arc<PropertyDef>, path: &'a [Seg], verb: &'a str, owner: &'a str) -> Candidate<'a> {
        Candidate { def, path, verb, owner, is_native: false }
    }

    fn rule(candidates: Vec<Candidate<'_>>) -> PropertyRule {
        let mut level = Level::new();
        candidates.into_iter().for_each(|c| level.add(c));
        level.finish().expect("declared")
    }

    fn who(sub: &str) -> Principal {
        Principal { subject: Some(sub.into()), ..Default::default() }
    }

    fn lit(s: &str) -> Seg {
        Seg::Lit(s.into())
    }

    #[test]
    fn an_instance_scope_outranks_a_more_specific_shared_one() {
        let shared = def(PropScope::Shared, "s", &["public"]);
        let instance = def(PropScope::Instance, "i", &["public"]);
        let (literal, wild) = ([lit("a"), lit("b")], [lit("a"), Seg::Wild]);
        let r = rule(vec![at(&shared, &literal, "s", "o"), at(&instance, &wild, "i", "o")]);
        assert!(!r.is_shared() && r.shared_path().is_none());
        assert_eq!(r.default_value(), Some(&serde_json::json!("i")));
    }

    #[test]
    fn any_final_declaration_makes_the_rule_final() {
        let plain = def(PropScope::Instance, "a", &["public"]);
        let fin = Arc::new(PropertyDef { final_: true, ..(*def(PropScope::Shared, "b", &["public"])).clone() });
        let path = [lit("a")];
        assert!(rule(vec![at(&plain, &path, "a", "o"), at(&fin, &path, "b", "o")]).is_final());
        assert!(!rule(vec![at(&plain, &path, "a", "o")]).is_final());
    }

    #[test]
    fn the_smallest_limit_of_a_level_counts_after_the_lists_and_final() {
        let limited = |max: u32, final_: bool| {
            let mut d = (*def(PropScope::Instance, "a", &["sub:alice"])).clone();
            (d.max_bytes, d.final_) = (NonZeroU32::new(max), final_);
            Arc::new(d)
        };
        let (plain, three, five, fin) =
            (def(PropScope::Instance, "a", &["public"]), limited(3, false), limited(5, false), limited(9, true));
        let path = [lit("a")];
        let of = |defs: &[&Arc<PropertyDef>]| {
            rule(defs.iter().zip(["a", "b", "c"]).map(|(d, verb)| at(d, &path, verb, "o")).collect())
        };
        let attrs = Attrs::new();
        let write = |r: &PropertyRule, who_: &str, set, v: Option<&str>| {
            r.check_write(&who(who_), "o", &attrs, set, v.map(serde_json::Value::from).as_ref())
        };
        let max = NonZeroU32::new(3).expect("three");
        assert_eq!(write(&of(&[&plain]), "alice", false, Some("abcdefgh")), Ok(()));
        let r = of(&[&five, &plain, &three]);
        assert_eq!(write(&r, "alice", false, Some("abc")), Ok(()));
        assert_eq!(write(&r, "alice", false, Some("abcd")), Err(Refused::Size(max)));
        assert_eq!(write(&r, "alice", true, None), Ok(()), "a removal has no size");
        assert_eq!(write(&r, "bob", false, Some("abcd")), Err(Refused::List));
        assert_eq!(write(&of(&[&three, &fin]), "alice", true, Some("abcd")), Err(Refused::Final));
    }

    #[test]
    fn a_nearer_level_replaces_a_further_limit() {
        let with = |max| {
            let mut d = (*def(PropScope::Instance, "a", &["public"])).clone();
            d.max_bytes = NonZeroU32::new(max);
            Arc::new(d)
        };
        let (far, near) = (with(2), with(9));
        let (short, long) = ([lit("a")], [lit("a"), lit("b")]);
        let r = rule(vec![at(&far, &short, "f", "o"), at(&near, &long, "n", "o")]);
        let v = serde_json::Value::from("abcdefgh");
        assert_eq!(r.check_write(&who("alice"), "o", &Attrs::new(), false, Some(&v)), Ok(()));
    }

    #[test]
    fn each_shared_list_names_its_own_verb_owner() {
        // `owner` in one list and a named subject in the other: each caller passes only its own.
        let owners = def(PropScope::Shared, "a", &["owner"]);
        let named = def(PropScope::Shared, "b", &["sub:alice", "sub:bob"]);
        let (literal, wild) = ([lit("a"), lit("b")], [lit("a"), Seg::Wild]);
        // The chosen declaration (the literal one) is offered last, so the swap has to keep owners aligned.
        let r = rule(vec![at(&named, &wild, "n", "carol"), at(&owners, &literal, "o", "alice")]);
        let attrs = Attrs::new();
        assert_eq!(r.shared_path(), Some("a/b"));
        assert!(r.admits_read(&who("alice"), "bob", &attrs));
        assert_eq!(r.check_write(&who("alice"), "bob", &attrs, false, None), Ok(()));
        assert!(!r.admits_read(&who("bob"), "bob", &attrs), "the object's owner is not a shared list's owner");
        assert!(!r.admits_member_read(&who("alice"), "alice", &attrs), "shared state is no member");
    }

    #[test]
    fn every_read_list_names_its_prop_subjects() {
        let a = def(PropScope::Instance, "a", &["prop:one", "public"]);
        let b = def(PropScope::Instance, "b", &["prop:two"]);
        let path = [lit("a")];
        let r = rule(vec![at(&a, &path, "a", "o"), at(&b, &path, "b", "o")]);
        assert_eq!(r.read_prop_names().collect::<Vec<_>>(), ["one", "two"]);
    }

    #[test]
    fn a_deeper_level_replaces_and_a_shallower_one_is_ignored() {
        let top = def(PropScope::Instance, "top", &["sub:alice"]);
        let near = def(PropScope::Instance, "near", &["sub:bob"]);
        let (root, child) = ([lit("a")], [lit("a"), lit("b")]);
        for order in [[0, 1], [1, 0]] {
            let mut level = Level::new();
            for i in order {
                level.add([at(&top, &root, "t", "o"), at(&near, &child, "n", "o")].into_iter().nth(i).unwrap());
            }
            assert!(level.closed_to(1) && !level.closed_to(2), "{order:?}");
            let r = level.finish().expect("declared");
            assert!(r.admits_read(&who("bob"), "o", &Attrs::new()), "{order:?}");
        }
    }

    #[test]
    fn a_tie_on_one_pattern_goes_to_the_smaller_verb_name_in_either_order() {
        let a = def(PropScope::Instance, "a", &["public"]);
        let b = def(PropScope::Instance, "b", &["public"]);
        let path = [lit("a")];
        for r in [
            rule(vec![at(&a, &path, "aa", "o"), at(&b, &path, "bb", "o")]),
            rule(vec![at(&b, &path, "bb", "o"), at(&a, &path, "aa", "o")]),
        ] {
            assert_eq!(r.default_value(), Some(&serde_json::json!("a")));
        }
    }

    #[test]
    fn a_tie_on_one_pattern_goes_to_a_native_before_a_smaller_verb_name() {
        let upload = def(PropScope::Instance, "upload", &["public"]);
        let native = def(PropScope::Instance, "native", &["public"]);
        let path = [lit("a")];
        let up = || at(&upload, &path, "aa", "o");
        let nat = || Candidate { is_native: true, ..at(&native, &path, "bb", "o") };
        for r in [rule(vec![up(), nat()]), rule(vec![nat(), up()])] {
            assert_eq!(r.default_value(), Some(&serde_json::json!("native")));
        }
    }

    #[test]
    fn one_record_declaring_a_name_twice_applies_both_and_the_first_is_chosen() {
        let first = def(PropScope::Instance, "first", &["public"]);
        let second = def(PropScope::Instance, "second", &["sub:alice"]);
        let path = [lit("a")];
        let r = rule(vec![at(&first, &path, "v", "o"), at(&second, &path, "v", "o")]);
        assert_eq!(r.default_value(), Some(&serde_json::json!("first")));
        assert!(!r.admits_read(&who("bob"), "o", &Attrs::new()), "the second list applies too");
    }
}
