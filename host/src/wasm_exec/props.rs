//! Shared property-access decision logic (ADR-0020 / ADR-0023).
//!
//! Pure functions over the loaded attribute maps, used by the component `object`
//! interface (`HostState`) and the bare-object data plane, so scope/ACL/`final`
//! semantics are defined once. The I/O lifecycle (load, lock, persist) is NOT
//! shared — each call site owns its own (the composition-capable component path
//! must not hold a store lock across a guest run, to avoid deadlock — see
//! `ObjData` / `persist_object_data` in the parent module).

use std::collections::{BTreeMap, HashMap};

use crate::auth::Principal;
use crate::policy::{PropScope, PropertyDef};

/// A host-side refusal of a data-property access (ADR-0020). Returned by
/// [`prop_write_check`] and, when the component `object::set` surfaces it, aborts
/// the whole invocation.
#[derive(Clone)]
pub(crate) enum Deny {
    /// The caller's identity does not satisfy the property's write ACL → 403.
    Forbidden(String),
    /// A write to an already-set `final` (write-once) property → 409.
    PropertyFinal(String),
}

/// `$`-prefixed names are RESERVED system fields (concepts.md §13, e.g. `$owner`).
/// The host manages them; they are never readable or writable by a guest verb or
/// a data-plane client, and never appear in an object's representation.
pub(crate) fn is_reserved_property(name: &str) -> bool {
    name.starts_with('$')
}

/// The value of property `name` honoring its scope and read ACL, or `None` if
/// absent or read-denied. Undeclared properties default to instance-scoped,
/// public-read (backward compatible). Reserved (`$`-prefixed) names read as None.
pub(crate) fn prop_read(
    props: &HashMap<String, PropertyDef>,
    principal: &Principal,
    owner: &str,
    instance: &BTreeMap<String, String>,
    shared: &BTreeMap<String, String>,
    name: &str,
) -> Option<String> {
    if is_reserved_property(name) {
        return None;
    }
    match props.get(name) {
        Some(p) => {
            if !p.acl.allows_read(principal, owner) {
                return None;
            }
            let map = if p.scope == PropScope::Shared { shared } else { instance };
            map.get(name).cloned()
        }
        None => instance.get(name).cloned(),
    }
}

/// Decide whether a write to property `name` is permitted. On success returns
/// whether the property is `shared`-scoped (so the caller routes the value to
/// the right map); on refusal returns the `Deny`. Undeclared properties default
/// to instance-scoped, mutable, write-allowed.
pub(crate) fn prop_write_check(
    props: &HashMap<String, PropertyDef>,
    principal: &Principal,
    owner: &str,
    instance: &BTreeMap<String, String>,
    shared: &BTreeMap<String, String>,
    name: &str,
) -> Result<bool, Deny> {
    if is_reserved_property(name) {
        return Err(Deny::Forbidden(format!("'{name}' is a reserved system field")));
    }
    match props.get(name) {
        Some(p) => {
            if !p.acl.allows_write(principal, owner) {
                return Err(Deny::Forbidden(format!(
                    "'{}' may not write property '{name}'",
                    principal.label()
                )));
            }
            let is_shared = p.scope == PropScope::Shared;
            let present = if is_shared {
                shared.contains_key(name)
            } else {
                instance.contains_key(name)
            };
            if p.final_ && present {
                return Err(Deny::PropertyFinal(format!(
                    "property '{name}' is final (write-once) and already set"
                )));
            }
            Ok(is_shared)
        }
        None => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{PropAcl, Subject};

    fn pdef(name: &str, scope: PropScope, final_: bool, read: Subject, write: Subject) -> PropertyDef {
        PropertyDef {
            name: name.to_string(),
            scope,
            final_,
            ty: None,
            default: None,
            inherit: false,
            acl: PropAcl { read: vec![read], write: vec![write] },
        }
    }
    fn pmap(p: PropertyDef) -> HashMap<String, PropertyDef> {
        let mut m = HashMap::new();
        m.insert(p.name.clone(), p);
        m
    }

    #[test]
    fn reserved_property_detects_dollar_prefix() {
        assert!(is_reserved_property("$owner"));
        assert!(!is_reserved_property("owner"));
        assert!(!is_reserved_property("document"));
    }

    #[test]
    fn prop_read_honors_reserved_scope_and_acl() {
        let mut instance = BTreeMap::new();
        instance.insert("doc".to_string(), "hi".to_string());
        instance.insert("$owner".to_string(), "alice".to_string());
        let mut shared = BTreeMap::new();
        shared.insert("count".to_string(), "5".to_string());
        let anon = Principal::anonymous();
        let alice = Principal { subject: Some("alice".into()), ..Default::default() };
        let empty: HashMap<String, PropertyDef> = HashMap::new();

        // Undeclared instance property → public read.
        assert_eq!(prop_read(&empty, &anon, "alice", &instance, &shared, "doc").as_deref(), Some("hi"));
        // Reserved system field → never readable.
        assert_eq!(prop_read(&empty, &alice, "alice", &instance, &shared, "$owner"), None);
        // Declared shared, public-read → reads the shared map.
        let sp = pmap(pdef("count", PropScope::Shared, false, Subject::Public, Subject::Owner));
        assert_eq!(prop_read(&sp, &anon, "alice", &instance, &shared, "count").as_deref(), Some("5"));
        // Declared read:owner → owner sees it, non-owner does not.
        let op = pmap(pdef("doc", PropScope::Instance, false, Subject::Owner, Subject::Owner));
        assert_eq!(prop_read(&op, &alice, "alice", &instance, &shared, "doc").as_deref(), Some("hi"));
        assert_eq!(prop_read(&op, &anon, "alice", &instance, &shared, "doc"), None);
    }

    #[test]
    fn prop_write_check_enforces_reserved_scope_acl_final() {
        let instance: BTreeMap<String, String> = BTreeMap::new();
        let mut shared: BTreeMap<String, String> = BTreeMap::new();
        let anon = Principal::anonymous();
        let empty: HashMap<String, PropertyDef> = HashMap::new();

        // Undeclared → allowed, instance-scoped.
        assert!(matches!(prop_write_check(&empty, &anon, "anonymous", &instance, &shared, "x"), Ok(false)));
        // Reserved system field → forbidden.
        assert!(matches!(prop_write_check(&empty, &anon, "anonymous", &instance, &shared, "$owner"), Err(Deny::Forbidden(_))));
        // Declared shared, public-write → Ok(true) (routes to shared).
        let sp = pmap(pdef("count", PropScope::Shared, false, Subject::Public, Subject::Public));
        assert!(matches!(prop_write_check(&sp, &anon, "anonymous", &instance, &shared, "count"), Ok(true)));
        // write:owner, caller is not the owner → forbidden.
        let op = pmap(pdef("k", PropScope::Instance, false, Subject::Public, Subject::Owner));
        assert!(matches!(prop_write_check(&op, &anon, "alice", &instance, &shared, "k"), Err(Deny::Forbidden(_))));
        // final + already present → property-final.
        let fp = pmap(pdef("once", PropScope::Shared, true, Subject::Public, Subject::Public));
        shared.insert("once".to_string(), "set".to_string());
        assert!(matches!(prop_write_check(&fp, &anon, "anonymous", &instance, &shared, "once"), Err(Deny::PropertyFinal(_))));
    }
}
