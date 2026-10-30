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
    /// A host rule refused the write under its own reserved code (ADR-0094's
    /// connector birth rule, restact#327).
    Refused { code: String, detail: String },
}

/// `$`-prefixed names are RESERVED system fields (concepts.md §13, e.g. `$owner`).
/// The host manages them; they are never readable or writable by a guest verb or
/// a data-plane client, and never appear in an object's representation.
pub(crate) fn is_reserved_property(name: &str) -> bool {
    name.starts_with('$')
}

/// The names a verb's write capability (`set`, `set-at`, `set-at-if`) refuses:
/// both reserved namespaces, `$` and `@`. The draft's Object Data Access text for
/// `set-at` says the call refuses "the reserved (`@`/`$`) namespaces"; the data
/// plane and the read paths reserve `$` only, so they keep `is_reserved_property`.
pub(crate) fn is_reserved_write_name(name: &str) -> bool {
    name.starts_with('$') || name.starts_with('@')
}

/// The value of property `name` honoring its scope and read ACL, or `None` if
/// absent or read-denied. Undeclared properties default to instance-scoped,
/// public-read (backward compatible). Reserved (`$`-prefixed) names read as None.
///
/// PROPERTY-VALUE INHERITANCE (ADR-0031, feature `property-inheritance`): when a
/// DECLARED property has no stored value on this object, fall back to the
/// declaration's `default`. Because the declaration is resolved up the ancestry,
/// a default set on a prototype is inherited by every descendant until one stores
/// its own value — the MOO "$thing has a default, a specific thing overrides it"
/// idea. The fallback applies only to declared properties (an undeclared property
/// has no declaration to carry a default).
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
            // A `prop:` matcher in the ACL resolves against the concrete
            // object's INSTANCE attrs — even for a shared-scoped property,
            // whose value lives elsewhere (ADR-0042).
            if !p.acl.allows_read_ctx(principal, owner, Some(instance)) {
                return None;
            }
            let map = if p.scope == PropScope::Shared { shared } else { instance };
            map.get(name).cloned().or_else(|| p.default.clone())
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
    if is_reserved_write_name(name) {
        return Err(Deny::Forbidden(format!("'{name}' is a reserved system field")));
    }
    match props.get(name) {
        Some(p) => {
            if !p.acl.allows_write_ctx(principal, owner, Some(instance)) {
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
        assert!(!is_reserved_property("@x"));
        assert!(is_reserved_write_name("@x") && is_reserved_write_name("$x") && !is_reserved_write_name("x"));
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
    fn prop_read_falls_back_to_declared_default() {
        // ADR-0031: a declared property with no stored value reads its default;
        // a stored value (an override) shadows it; an undeclared property has none.
        let instance: BTreeMap<String, String> = BTreeMap::new();
        let shared: BTreeMap<String, String> = BTreeMap::new();
        let anon = Principal::anonymous();
        let mut withdef = pdef("aura", PropScope::Instance, false, Subject::Public, Subject::Public);
        withdef.default = Some("an unremarkable aura".to_string());
        let p = pmap(withdef);
        // absent value -> the inherited default
        assert_eq!(
            prop_read(&p, &anon, "anonymous", &instance, &shared, "aura").as_deref(),
            Some("an unremarkable aura")
        );
        // a stored value overrides the default
        let mut over = instance.clone();
        over.insert("aura".to_string(), "a rosy glow".to_string());
        assert_eq!(
            prop_read(&p, &anon, "anonymous", &over, &shared, "aura").as_deref(),
            Some("a rosy glow")
        );
        // read-denied still returns None, never the default
        let mut secret = pdef("aura", PropScope::Instance, false, Subject::Owner, Subject::Owner);
        secret.default = Some("hidden".to_string());
        assert_eq!(prop_read(&pmap(secret), &anon, "alice", &instance, &shared, "aura"), None);
        // undeclared property: no declaration, so no default
        let empty: HashMap<String, PropertyDef> = HashMap::new();
        assert_eq!(prop_read(&empty, &anon, "anonymous", &instance, &shared, "aura"), None);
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
