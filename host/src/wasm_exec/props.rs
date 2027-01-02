//! Shared property-access decision logic (ADR-0020 / ADR-0023).
//!
//! Pure functions over the loaded attribute maps, used by the component `object`
//! interface (`HostState`) and the bare-object data plane, so scope/ACL/`final`
//! semantics are defined once. The I/O lifecycle (load, lock, persist) is NOT
//! shared — each call site owns its own (the composition-capable component path
//! must not hold a store lock across a guest run, to avoid deadlock — see
//! `ObjData` / `persist_object_data` in the parent module).

use crate::auth::Principal;
use crate::registry::{PropertyRule, Refused};

/// A host-side refusal of a data-property access (ADR-0020), returned by [`prop_write_check`] and the bound
/// write checks. A declared property's `acl` or `final` refusal also ends the frame (restactd#2480); a size
/// refusal does not (ADR-0238).
#[derive(Clone)]
pub(crate) enum Deny {
    /// A reserved name or the object's own policy refused the write → 403.
    Forbidden(String),
    /// The caller's identity does not satisfy a declared property's write ACL → 403.
    PropertyForbidden(String),
    /// A write to an already-set `final` (write-once) property → 409.
    PropertyFinal(String),
    /// A value over a declared property's `maxBytes` → 413.
    PropertyTooLarge(String),
    /// A host rule refused the write under its own reserved code (ADR-0094's
    /// connector birth rule, restact#327).
    Refused { code: String, detail: String },
}

impl Deny {
    /// [`crate::InvokeError::passed_property_lists`] for the bound write checks.
    pub(crate) fn passed_property_lists(&self) -> bool {
        matches!(self, Deny::PropertyFinal(_) | Deny::PropertyTooLarge(_))
    }
}

/// `$`- and `@`-prefixed names are RESERVED (concepts.md §13, e.g. `$owner`).
/// The host manages them; they are never readable or writable by a guest verb or
/// a data-plane client, never declarable, and never appear in an object's
/// representation. One rule for every path that reserves property names.
pub(crate) fn is_reserved_property(name: &str) -> bool {
    name.starts_with('$') || name.starts_with('@')
}

/// The value of property `name` honoring its scope and read ACL, or `None` if
/// absent or read-denied. Undeclared properties default to instance-scoped,
/// public-read (backward compatible). Reserved (`$`-prefixed) names read as None.
///
/// `rule` is the one in effect for `name` (`None` = undeclared); `object_owner` and
/// `instance` belong to the concrete object.
///
/// PROPERTY-VALUE INHERITANCE (ADR-0031, feature `property-inheritance`): when a
/// DECLARED `inherit` instance property has no stored value on this object, fall
/// back to the declaration's `default` (a non-`inherit` or `shared` member reads
/// absent; ADR-0031 §2). Because the declaration is resolved up the ancestry,
/// a default set on a prototype is inherited by every descendant until one stores
/// its own value — the MOO "$thing has a default, a specific thing overrides it"
/// idea. The fallback applies only to such properties (an undeclared property
/// has no declaration to carry a default).
pub(crate) fn prop_read(
    rule: Option<&PropertyRule>,
    principal: &Principal,
    object_owner: &str,
    instance: &crate::store::Attrs,
    shared: &crate::store::Attrs,
    name: &str,
) -> Option<serde_json::Value> {
    if is_reserved_property(name) {
        return None;
    }
    match rule {
        Some(rule) => {
            // A `prop:` matcher resolves against the concrete object's INSTANCE attrs, even
            // for a shared rule, whose value lives elsewhere (ADR-0042).
            if !rule.admits_read(principal, object_owner, instance) {
                return None;
            }
            let map = if rule.is_shared() { shared } else { instance };
            // Only an `inherit` instance member carries its default to readers.
            map.get(name).cloned().or_else(|| rule.inherits().then(|| rule.default_value().cloned()).flatten())
        }
        None => instance.get(name).cloned(),
    }
}

/// Decide whether a write to property `name` is permitted. On success returns
/// whether the property is `shared`-scoped (so the caller routes the value to
/// the right map); on refusal returns the `Deny`. Undeclared properties default
/// to instance-scoped, mutable, write-allowed. `value` is `None` for a removal.
pub(crate) fn prop_write_check(
    rule: Option<&PropertyRule>,
    principal: &Principal,
    object_owner: &str,
    instance: &crate::store::Attrs,
    shared: &crate::store::Attrs,
    name: &str,
    value: Option<&serde_json::Value>,
) -> Result<bool, Deny> {
    if is_reserved_property(name) {
        return Err(Deny::Forbidden(format!("'{name}' is in a reserved namespace")));
    }
    match rule {
        Some(rule) => {
            let is_shared = rule.is_shared();
            let present = if is_shared { shared.contains_key(name) } else { instance.contains_key(name) };
            rule.check_write(principal, object_owner, instance, present, value).map_err(|refused| {
                let detail = refused.detail(name);
                match refused {
                    Refused::List => Deny::PropertyForbidden(detail),
                    Refused::Final => Deny::PropertyFinal(detail),
                    Refused::Size(_) => Deny::PropertyTooLarge(detail),
                }
            })?;
            Ok(is_shared)
        }
        None => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{PropAcl, PropScope, PropertyDef, Subject};

    fn pdef(name: &str, scope: PropScope, final_: bool, read: Subject, write: Subject) -> PropertyDef {
        PropertyDef {
            name: name.to_string(),
            scope,
            final_,
            ty: None,
            default: None,
            max_bytes: None,
            inherit: false,
            acl: PropAcl { read: vec![read], write: vec![write] },
        }
    }
    fn rule(p: PropertyDef) -> Option<PropertyRule> {
        Some(PropertyRule::of(p, "alice"))
    }

    #[test]
    fn reserved_property_detects_dollar_prefix() {
        assert!(is_reserved_property("$owner"));
        assert!(is_reserved_property("@x") && is_reserved_property("$x") && !is_reserved_property("x"));
        assert!(!is_reserved_property("owner"));
        assert!(!is_reserved_property("document"));
    }

    #[test]
    fn prop_read_honors_reserved_scope_and_acl() {
        let mut instance = crate::store::Attrs::new();
        instance.insert("doc".to_string(), serde_json::Value::from("hi".to_string()));
        instance.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
        let mut shared = crate::store::Attrs::new();
        shared.insert("count".to_string(), serde_json::Value::from("5".to_string()));
        let anon = Principal::anonymous();
        let alice = Principal { subject: Some("alice".into()), ..Default::default() };

        // Undeclared instance property → public read.
        assert_eq!(
            prop_read(None, &anon, "alice", &instance, &shared, "doc").as_ref().and_then(|v| v.as_str()),
            Some("hi")
        );
        // Reserved system field → never readable.
        assert_eq!(prop_read(None, &alice, "alice", &instance, &shared, "$owner"), None);
        // Declared shared, public-read → reads the shared map.
        let sp = rule(pdef("count", PropScope::Shared, false, Subject::Public, Subject::Owner));
        assert_eq!(
            prop_read(sp.as_ref(), &anon, "alice", &instance, &shared, "count").as_ref().and_then(|v| v.as_str()),
            Some("5")
        );
        // Declared read:owner → owner sees it, non-owner does not.
        let op = rule(pdef("doc", PropScope::Instance, false, Subject::Owner, Subject::Owner));
        assert_eq!(
            prop_read(op.as_ref(), &alice, "alice", &instance, &shared, "doc").as_ref().and_then(|v| v.as_str()),
            Some("hi")
        );
        assert_eq!(prop_read(op.as_ref(), &anon, "alice", &instance, &shared, "doc"), None);
    }

    #[test]
    fn prop_read_falls_back_to_declared_default() {
        // A declared default is read only for an `inherit` instance member with no
        // stored value; every other unset member reads absent (ADR-0040).
        let instance: crate::store::Attrs = crate::store::Attrs::new();
        let shared: crate::store::Attrs = crate::store::Attrs::new();
        let anon = Principal::anonymous();
        let with = |scope, inherit: bool| {
            let mut d = pdef("aura", scope, false, Subject::Public, Subject::Public);
            d.default = Some(serde_json::json!("dflt"));
            d.inherit = inherit;
            rule(d)
        };
        let read = |p: Option<PropertyRule>, i: &crate::store::Attrs, s: &crate::store::Attrs| {
            prop_read(p.as_ref(), &anon, "anonymous", i, s, "aura")
        };
        // inherit instance member, no value -> the default
        assert_eq!(read(with(PropScope::Instance, true), &instance, &shared), Some(serde_json::json!("dflt")));
        // non-inherit instance member, no value -> absent
        assert_eq!(read(with(PropScope::Instance, false), &instance, &shared), None);
        // shared member, no value -> absent
        assert_eq!(read(with(PropScope::Shared, false), &instance, &shared), None);
        // shared + inherit: still no default (inherit is instance-only)
        let mut sh_inh = pdef("aura", PropScope::Shared, false, Subject::Public, Subject::Public);
        sh_inh.default = Some(serde_json::json!("dflt"));
        sh_inh.inherit = true;
        assert_eq!(read(rule(sh_inh), &instance, &shared), None);
        // a stored value still wins, for each shape
        let mut over = instance.clone();
        over.insert("aura".to_string(), serde_json::Value::from("rosy".to_string()));
        assert_eq!(
            read(with(PropScope::Instance, false), &over, &shared).as_ref().and_then(|v| v.as_str()),
            Some("rosy")
        );
        assert_eq!(
            read(with(PropScope::Instance, true), &over, &shared).as_ref().and_then(|v| v.as_str()),
            Some("rosy")
        );
        let mut sh = shared.clone();
        sh.insert("aura".to_string(), serde_json::Value::from("rosy".to_string()));
        assert_eq!(
            read(with(PropScope::Shared, false), &instance, &sh).as_ref().and_then(|v| v.as_str()),
            Some("rosy")
        );
        // read-denied still returns None, never the default
        let mut secret = pdef("aura", PropScope::Instance, false, Subject::Owner, Subject::Owner);
        secret.default = Some(serde_json::json!("hidden"));
        secret.inherit = true;
        assert_eq!(prop_read(rule(secret).as_ref(), &anon, "alice", &instance, &shared, "aura"), None);
        // undeclared property: no declaration, so no default
        assert_eq!(prop_read(None, &anon, "anonymous", &instance, &shared, "aura"), None);
    }

    #[test]
    fn prop_write_check_enforces_reserved_scope_acl_final() {
        let instance: crate::store::Attrs = crate::store::Attrs::new();
        let mut shared: crate::store::Attrs = crate::store::Attrs::new();
        let anon = Principal::anonymous();

        // Undeclared → allowed, instance-scoped.
        assert!(matches!(prop_write_check(None, &anon, "anonymous", &instance, &shared, "x", None), Ok(false)));
        // Reserved system field → forbidden.
        assert!(matches!(
            prop_write_check(None, &anon, "anonymous", &instance, &shared, "$owner", None),
            Err(Deny::Forbidden(_))
        ));
        // Declared shared, public-write → Ok(true) (routes to shared).
        let sp = rule(pdef("count", PropScope::Shared, false, Subject::Public, Subject::Public));
        assert!(matches!(
            prop_write_check(sp.as_ref(), &anon, "anonymous", &instance, &shared, "count", None),
            Ok(true)
        ));
        // write:owner, caller is not the owner → forbidden.
        let op = rule(pdef("k", PropScope::Instance, false, Subject::Public, Subject::Owner));
        assert!(matches!(
            prop_write_check(op.as_ref(), &anon, "alice", &instance, &shared, "k", None),
            Err(Deny::PropertyForbidden(_))
        ));
        // final + already present → property-final.
        let fp = rule(pdef("once", PropScope::Shared, true, Subject::Public, Subject::Public));
        shared.insert("once".to_string(), serde_json::Value::from("set".to_string()));
        assert!(matches!(
            prop_write_check(fp.as_ref(), &anon, "anonymous", &instance, &shared, "once", None),
            Err(Deny::PropertyFinal(_))
        ));
    }
}
